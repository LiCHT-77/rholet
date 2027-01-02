import type { Rholet } from "@rholet/sdk";
import { mirrored, routingHeaders } from "./headers";
import { report } from "./inbox";
import { HEADER_MISMATCH, type RequestOptions, type Server, SignInRequired } from "./server";

export const EVENTS = "io.modelcontextprotocol/events";

const STATE = "events";
const MIN_POLL_MS = 1000;
const RETRY_BASE_MS = 1000;
const DEFAULT_POLL_MS = 30_000;
const DEFAULT_TIMEOUT_SECONDS = 60;
const HEARTBEAT_MS = 30_000;
const DEAD_AFTER_HEARTBEATS = 3;
const GATHER_MS = 1000;
const MAX_REPLAY_MS = 24 * 60 * 60 * 1000;
const MAX_RETRY_MS = 5 * 60 * 1000;
const STABLE_AFTER_MS = 60_000;
const MAX_DRAIN = 100;
const MAX_CORRECTIONS = 2;
const MAX_REMEMBERED = 500;
const MAX_DATA = 8000;

const INVALID_PARAMS = -32602;
const NOT_FOUND = -32023;
const FORBIDDEN = -32024;
const UNSUPPORTED = -32026;
const FINAL = [INVALID_PARAMS, -32601, NOT_FOUND, FORBIDDEN, UNSUPPORTED];

interface Subscription {
  id: string;
  server: string;
  name: string;
  arguments: Record<string, unknown>;
  mode: "push" | "poll";
  /** Where to go on. Null starts from now. */
  cursor: string | null;
  /** Events the model already knows of. */
  seen: string[];
}

interface Running {
  stop(): void;
  /** Ends the wait for the next try. */
  retry(): void;
  finished: Promise<void>;
}

interface EventTiming {
  minPollMs: number;
  gatherMs: number;
  retryBaseMs: number;
  confirmTimeoutMs?: number;
}

const describe = (type: any) =>
  JSON.stringify({
    event: type.name,
    title: type.title,
    description: type.description,
    arguments: type.inputSchema,
    data: type.payloadSchema,
    ...(modeOf(type) ? {} : { unavailable: "it is only delivered to a public web address, which this session does not have" }),
  });

const modeOf = ({ delivery = [] }: any): Subscription["mode"] | undefined =>
  (["push", "poll"] as const).find((mode) => delivery.includes(mode));

/** Follows what happens at servers, and tells the model even when no turn runs. */
export class Events {
  readonly #types = new Map<string, any[]>();
  readonly #running = new Map<string, Running>();
  readonly #timing: EventTiming;
  #waiting: string[] = [];
  #telling?: Promise<void>;

  constructor(
    readonly rholet: Rholet,
    readonly find: (name: string) => Server,
  ) {
    const timing = rholet.config.event_timing ?? {};
    this.#timing = {
      minPollMs: timing.min_poll_ms ?? MIN_POLL_MS,
      gatherMs: timing.gather_ms ?? GATHER_MS,
      retryBaseMs: timing.retry_base_ms ?? RETRY_BASE_MS,
      confirmTimeoutMs: timing.confirm_timeout_ms,
    };
  }

  #all(): Record<string, Subscription> {
    return this.rholet.state.get(STATE) ?? {};
  }

  #update(id: string, patch: Partial<Subscription>) {
    const all = this.#all();
    if (all[id]) this.rholet.state.set(STATE, { ...all, [id]: { ...all[id], ...patch } });
  }

  #remove(id: string) {
    const { [id]: _, ...others } = this.#all();
    this.rholet.state.set(STATE, others);
  }

  async refresh(server: Server) {
    if (!server.extension(EVENTS)) return void this.#types.delete(server.name);
    const types = await server.list("events/list", "events");
    const usable = types.filter((type) => {
      try {
        mirrored(type.inputSchema);
        return true;
      } catch (error: any) {
        this.rholet.log.warn(`[${server.name}] event ${type.name}: ${error.message}`);
        return false;
      }
    });
    this.#types.set(server.name, usable);
  }

  types(server: string) {
    return this.#types.get(server) ?? [];
  }

  describeTypes(server: string) {
    return this.types(server).map(describe).join("\n") || `${server} offers no events.`;
  }

  describe() {
    return Object.values(this.#all()).map(
      ({ id, server, name, arguments: input, mode }) => `${id}: ${name} of ${server} ${JSON.stringify(input)} (${mode})`,
    );
  }

  /** Goes on with the subscriptions to a server that is connected now. */
  resume(server: Server) {
    if (!server.extension(EVENTS)) return;
    for (const { id, server: owner } of Object.values(this.#all())) {
      if (owner !== server.name) continue;
      const running = this.#running.get(id);
      if (running) running.retry();
      else this.#start(id);
    }
  }

  async subscribe(server: Server, name: string, input: Record<string, unknown>, options: RequestOptions) {
    const type = this.types(server.name).find((type) => type.name === name);
    if (!type) throw new Error(`${server.name} has no event ${name}`);
    const mode = modeOf(type);
    if (!mode) throw new Error(`${name} is only delivered to a public web address, which this session does not have`);
    const problem = this.rholet.schema.validate(type.inputSchema ?? {}, input, "arguments");
    if (problem) throw new Error(problem);
    const same = Object.values(this.#all()).find(
      (other) => other.server === server.name && other.name === name && JSON.stringify(other.arguments) === JSON.stringify(input),
    );
    if (same) return same.id;
    const ids = Object.keys(this.#all()).map((id) => Number(id.slice(1)));
    const id = `e${Math.max(0, ...ids) + 1}`;
    const subscription: Subscription = { id, server: server.name, name, arguments: input, mode, cursor: null, seen: [] };
    this.rholet.state.set(STATE, { ...this.#all(), [id]: subscription });
    try {
      await this.#start(id, options);
    } catch (error) {
      await this.unsubscribe(id);
      throw error;
    }
    return id;
  }

  async unsubscribe(id: string) {
    if (!this.#all()[id]) throw new Error(`there is no subscription ${id}`);
    this.#remove(id);
    const running = this.#running.get(id);
    running?.stop();
    await running?.finished;
  }

  /** With `first`, resolves once the server confirmed the subscription, and gives up when it does not. */
  #start(id: string, first?: RequestOptions) {
    const stopped = new AbortController();
    const stop = () => stopped.abort();
    first?.signal?.addEventListener("abort", stop);
    const running: Running = { stop, retry: () => {}, finished: Promise.resolve() };
    this.#running.set(id, running);
    const confirmed = new Promise<void>((resolve, reject) => {
      let isConfirmed = !first;
      const confirm = () => {
        isConfirmed = true;
        resolve();
      };
      const end = async (error: Error) => {
        this.#running.delete(id);
        if (!isConfirmed || stopped.signal.aborted) return reject(error);
        if (error instanceof SignInRequired) return;
        const { server, name } = this.#all()[id];
        this.#remove(id);
        await this.#tell(`The subscription ${id} to ${name} of ${server} ended: ${error.message}`);
      };
      const wait = (ms: number) => {
        const timer = new AbortController();
        running.retry = () => timer.abort();
        stopped.signal.addEventListener("abort", running.retry);
        return this.rholet.sleep(ms, { signal: timer.signal }).catch(() => {});
      };
      const run = async () => {
        let [failures, corrections] = [0, 0];
        while (!stopped.signal.aborted) {
          const since = Date.now();
          try {
            const { mode, server } = this.#all()[id];
            if (mode === "push") await this.#stream(id, this.find(server), stopped.signal, confirm);
            else await this.#poll(id, this.find(server), stopped.signal, confirm);
          } catch (error: any) {
            if (error instanceof SignInRequired) throw error;
            const outdated = error.code === HEADER_MISMATCH || error.data?.reason === "schema_changed";
            if (outdated && corrections++ < MAX_CORRECTIONS) {
              await this.#adapt(id);
              continue;
            }
            if (!isConfirmed || outdated || FINAL.includes(error.code)) throw error;
            this.rholet.log.info(`subscription ${id}:`, error);
          }
          const wasStable = Date.now() - since > STABLE_AFTER_MS;
          [failures, corrections] = wasStable ? [0, 0] : [failures + 1, corrections];
          await wait(Math.min(MAX_RETRY_MS, this.#timing.retryBaseMs * 2 ** failures) * (0.5 + Math.random()));
        }
        throw new Error("the subscription was cancelled");
      };
      running.finished = run()
        .catch(end)
        .catch((error) => this.rholet.log.warn(`subscription ${id}:`, error));
    });
    confirmed.catch(() => {});
    return confirmed.finally(() => first?.signal?.removeEventListener("abort", stop));
  }

  /** Fits a subscription to an event type that changed on the server. */
  async #adapt(id: string) {
    const { server, name, arguments: input } = this.#all()[id];
    await this.refresh(this.find(server));
    const type = this.types(server).find((type) => type.name === name);
    if (!type) throw new Error("the server no longer offers it");
    const problem = this.rholet.schema.validate(type.inputSchema ?? {}, input, "arguments");
    if (problem) throw new Error(`the server changed what it takes: ${problem}`);
    const mode = modeOf(type);
    if (!mode) throw new Error("the server changed how it is delivered");
    this.#update(id, { mode });
  }

  #request(id: string) {
    const { name, arguments: input, cursor, server } = this.#all()[id];
    const type = this.types(server).find((type) => type.name === name);
    return {
      params: { name, arguments: input, cursor, ...(cursor !== null && { maxAgeMs: MAX_REPLAY_MS }) },
      headers: routingHeaders(name, type?.inputSchema ?? {}, input),
    };
  }

  async #poll(id: string, server: Server, signal: AbortSignal, confirm: () => void) {
    for (let drained = 0; !signal.aborted; ) {
      const { params, headers } = this.#request(id);
      const result = await server.request("events/poll", params, { signal, headers });
      confirm();
      await this.#deliver(id, result.events ?? [], result.cursor, result.truncated);
      if (result.hasMore && ++drained < MAX_DRAIN) continue;
      drained = 0;
      await this.rholet.sleep(Math.max(this.#timing.minPollMs, result.nextPollMs ?? DEFAULT_POLL_MS), { signal });
    }
  }

  async #stream(id: string, server: Server, signal: AbortSignal, confirm: () => void) {
    const { params, headers } = this.#request(id);
    const closed = new AbortController();
    const close = () => closed.abort();
    signal.addEventListener("abort", close);
    const arrived: any[] = [];
    let ended: unknown;
    let isActive = false;
    let heard = Date.now();
    let interval = HEARTBEAT_MS;
    let work = Promise.resolve();
    /** Steps run in order. After one failed the rest is dropped, so that the next stream repeats them. */
    const then = (step: () => void | Promise<void>) => {
      work = work.then(step);
      work.catch(close);
    };
    const stream = (method: string, message: any) => {
      heard = Date.now();
      if (method === "notifications/events/active") {
        isActive = true;
        interval = message.heartbeatMs ?? interval;
        then(() => this.#deliver(id, [], message.cursor, message.truncated));
        confirm();
      }
      if (method === "notifications/events/event") {
        arrived.push(message);
        then(async () => {
          const batch = arrived.splice(0);
          if (batch.length > 0) await this.#deliver(id, batch, batch.at(-1).cursor);
        });
      }
      if (method === "notifications/events/heartbeat") then(() => this.#update(id, { cursor: message.cursor ?? null }));
      if (method === "notifications/events/error") this.rholet.log.info(`subscription ${id}:`, message.error);
      if (method === "notifications/events/terminated") {
        const { code, message: text, data } = message.error ?? {};
        ended = Object.assign(new Error(text ?? "the server ended it"), { code: code ?? FORBIDDEN, data });
        close();
      }
    };
    const watch = async () => {
      while (!closed.signal.aborted) {
        await this.rholet.sleep(interval, { signal: closed.signal });
        if (Date.now() - heard >= interval * DEAD_AFTER_HEARTBEATS) return close();
      }
    };
    if ("url" in server.config) watch().catch(() => {});
    const confirmBy = this.#timing.confirmTimeoutMs ?? (server.config.timeout_seconds ?? DEFAULT_TIMEOUT_SECONDS) * 1000;
    this.rholet.sleep(confirmBy, { signal: closed.signal }).then(() => isActive || close(), () => {});
    try {
      const options = { signal: closed.signal, headers, stream, timeoutMs: 0 };
      await server.request("events/stream", { ...params, heartbeatMs: HEARTBEAT_MS }, options);
    } catch (error) {
      if (!closed.signal.aborted) ended = error;
    }
    close();
    signal.removeEventListener("abort", close);
    await work;
    if (ended) throw ended;
    if (!isActive && !signal.aborted) throw new Error("the server did not confirm the subscription");
  }

  /** Tells the model about events it does not know yet, and only then moves the cursor on. */
  async #deliver(id: string, events: any[], cursor?: string | null, truncated = false) {
    const subscription = this.#all()[id];
    if (!subscription) return;
    const { server, seen } = subscription;
    const named = new Map(events.map((event) => [event?.eventId, event]));
    const fresh = [...named.values()].filter(({ eventId }) => typeof eventId === "string" && !seen.includes(eventId));
    const lines = fresh.map(({ name, eventId, timestamp, data }) => {
      const text = JSON.stringify(data ?? null);
      const shown = text.length > MAX_DATA ? { cut: text.slice(0, MAX_DATA) } : { data };
      return JSON.stringify({ subscription: id, server, event: name, eventId, timestamp, ...shown });
    });
    if (truncated && subscription.cursor !== null) {
      lines.unshift(`Events of subscription ${id} were lost. Look at the current state if that matters.`);
    }
    if (lines.length > 0) await this.#tell(lines.join("\n"));
    const known = [...seen, ...fresh.map((event) => event.eventId)].slice(-MAX_REMEMBERED);
    this.#update(id, { cursor: cursor ?? null, ...(fresh.length > 0 && { seen: known }) });
  }

  /** Gathers what arrives within a moment into one message. */
  #tell(text: string) {
    this.#waiting.push(text);
    this.#telling ??= (async () => {
      await this.rholet.sleep(this.#timing.gatherMs);
      const texts = this.#waiting;
      [this.#waiting, this.#telling] = [[], undefined];
      await report(this.rholet, texts.join("\n"));
    })();
    return this.#telling;
  }
}

export const registerEventTools = (rholet: Rholet, find: (name: string) => Server, events: Events) => {
  const server = { type: "string", description: "Name of the MCP server" };
  rholet.tools.register({
    name: "mcp__list_events",
    description: "List the events of an MCP server that you can subscribe to, and the subscriptions you have.",
    parameters: { type: "object", properties: { server }, required: ["server"], additionalProperties: false },
    parallel: true,
    permission: ({ server }) => ({ kind: "none", title: `${server}: list events` }),
    run: ({ server }) =>
      [events.describeTypes(find(server).name), ...events.describe().map((line) => `Subscribed: ${line}`)].join("\n"),
  });
  rholet.tools.register({
    name: "mcp__subscribe_event",
    description:
      "Subscribe to an event of an MCP server. Each time it happens you get a message, also when you are not working, " +
      "until you unsubscribe. Look up the event with mcp__list_events first.",
    parameters: {
      type: "object",
      properties: { server, event: { type: "string" }, arguments: { type: "object" } },
      required: ["server", "event"],
      additionalProperties: false,
    },
    permission: ({ server, event, arguments: input }) => ({
      kind: "other",
      title: `${server}: subscribe to ${event}`,
      detail: JSON.stringify(input ?? {}, null, 2),
    }),
    async run({ server, event, arguments: input = {} }, { signal, callId }) {
      const id = await events.subscribe(find(server), event, input, { signal, callId });
      return `Subscribed as ${id}.`;
    },
  });
  rholet.tools.register({
    name: "mcp__unsubscribe_event",
    description: "End a subscription to an event of an MCP server.",
    parameters: {
      type: "object",
      properties: { subscription: { type: "string", description: "For example e1" } },
      required: ["subscription"],
      additionalProperties: false,
    },
    permission: ({ subscription }) => ({ kind: "none", title: `end the subscription ${subscription}` }),
    async run({ subscription }) {
      await events.unsubscribe(subscription);
      return `Ended ${subscription}.`;
    },
  });
};
