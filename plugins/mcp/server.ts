import type { McpConnection, McpError, McpServer, Rholet } from "@rholet/sdk";
import { elicit } from "./elicitation";

const MAX_INPUT_ROUNDS = 10;
const MAX_SIGN_INS = 2;
const MAX_PAGES = 1000;
const RECONNECT_DELAYS = [1, 2, 4, 8, 16];
const STABLE_AFTER_MS = 60_000;

export const HEADER_MISMATCH = -32020;
const URL_ELICITATION_REQUIRED = -32042;

/** Requests that a server may answer by asking for more input. */
const INPUT_METHODS = ["tools/call", "prompts/get", "resources/read"];

export class RequestFailure extends Error {
  readonly code: number;
  readonly data: any;
  constructor(error: McpError) {
    super(error.message);
    this.code = error.code;
    this.data = error.data;
  }
}

export class SignInRequired extends Error {
  constructor(server: string) {
    super(`it needs you to sign in; run /mcp login ${server}`);
  }
}

export interface RequestOptions {
  signal?: AbortSignal;
  /** The tool call this belongs to. Only then may the user be asked to sign in on the way. */
  callId?: string;
  progress?(text: string): void;
  fresh?: boolean;
  timeoutMs?: number;
  headers?: Record<string, string>;
  /** Gets the notifications on the stream that the request opens. */
  stream?: Listener;
}

type Listener = (method: string, params: any) => void;

/** Whether a result answers the request. If not, it asks for input. */
const isFinal = (method: string, result: any) => {
  const type = result.resultType ?? "complete";
  if (type === "complete" || (type === "task" && method === "tools/call")) return true;
  if (type !== "input_required" || !INPUT_METHODS.includes(method)) {
    throw new Error(`${method} returned the unknown result type ${type}`);
  }
  return false;
};

export class Server {
  connection?: McpConnection;
  /** Why there is no connection. */
  problem?: string;
  /** Runs after every connect, before requests that waited for it. */
  onConnect: () => Promise<void> = async () => {};
  readonly #listeners = new Set<Listener>();
  readonly #progress = new Map<string, (params: any) => void>();
  readonly #streams = new Map<string, Listener>();
  readonly #calls = new Set<string>();
  #opening?: Promise<McpConnection>;
  #signIn?: { paste(address: string): Promise<void> };
  #challenge?: string;
  #failures = 0;
  #nextKey = 1;

  constructor(
    readonly rholet: Rholet,
    readonly name: string,
    readonly config: McpServer,
    readonly capabilities: object,
  ) {}

  get offers(): Record<string, any> {
    return this.connection?.server.capabilities ?? {};
  }

  /** Servers of this era take every request on its own; older ones keep a session. */
  get modern() {
    return (this.connection?.server.protocolVersion ?? "") >= "2026-07-28";
  }

  /** The settings of an extension the server offers. All of them build on the modern protocol. */
  extension(id: string): any {
    return this.modern ? this.offers.extensions?.[id] : undefined;
  }

  onNotification(listener: Listener) {
    this.#listeners.add(listener);
    return { dispose: () => this.#listeners.delete(listener) };
  }

  connect(): Promise<McpConnection> {
    if (this.connection) return Promise.resolve(this.connection);
    this.#opening ??= this.#open().finally(() => (this.#opening = undefined));
    return this.#opening;
  }

  async #open() {
    const { rholet, name } = this;
    try {
      const opened = await rholet.mcp.connect({
        name,
        server: this.config,
        client: { name: "rholet", version: rholet.plugin.version, capabilities: this.capabilities },
      });
      if ("unauthorized" in opened) {
        this.#challenge = opened.unauthorized;
        throw new SignInRequired(name);
      }
      this.connection = opened;
      this.problem = undefined;
      this.#read(opened, Date.now()).catch((error) => rholet.log.warn(`[${name}]`, error));
      await this.onConnect();
      return opened;
    } catch (error: any) {
      this.problem = error.message;
      const { connection } = this;
      this.connection = undefined;
      await connection?.close();
      throw error;
    }
  }

  async disconnect() {
    const { connection } = this;
    this.connection = undefined;
    await connection?.close();
  }

  #elicit(params: any, signal: AbortSignal) {
    const callId = this.#calls.size === 1 ? [...this.#calls][0] : undefined;
    return elicit(this.rholet, this.name, params, { callId, signal });
  }

  async #read(connection: McpConnection, since: number) {
    const asked = new Map<number, AbortController>();
    for await (const event of connection.events()) {
      if (event.type === "elicitation") {
        const withdrawn = new AbortController();
        asked.set(event.id, withdrawn);
        this.#elicit(event.params, withdrawn.signal)
          .then((answer) => connection.respond(event.id, answer))
          .catch(() => {})
          .finally(() => asked.delete(event.id));
      }
      if (event.type === "withdrawn") asked.get(event.id)?.abort();
      if (event.type === "progress") this.#progress.get(event.key)?.(event.params);
      if (event.type === "notification") {
        if (event.key) this.#streams.get(event.key)?.(event.method, event.params);
        for (const listener of this.#listeners) listener(event.method, event.params);
      }
      if (event.type === "closed") break;
    }
    for (const withdrawn of asked.values()) withdrawn.abort();
    if (this.connection !== connection) return;
    this.connection = undefined;
    await connection.close().catch(() => {});
    if (Date.now() - since > STABLE_AFTER_MS) this.#failures = 0;
    await this.#reconnect();
  }

  async #reconnect() {
    let problem = "it closed the connection";
    while (!this.connection && this.#failures < RECONNECT_DELAYS.length) {
      await this.rholet.sleep(RECONNECT_DELAYS[this.#failures++] * 1000 * (0.75 + Math.random() / 2));
      try {
        await this.connect();
        return;
      } catch (error: any) {
        problem = error.message;
        if (error instanceof SignInRequired) break;
      }
    }
    if (!this.connection) {
      this.problem = problem;
      this.rholet.ui.notify(`MCP server ${this.name} is unavailable: ${problem}`, "warning");
    }
  }

  /** Lets the user sign in and waits until that is done. */
  async signIn(challenge: string | undefined, options: { callId?: string; signal?: AbortSignal }) {
    const signIn = await this.rholet.mcp.signIn({ server: this.config, challenge: challenge || this.#challenge }, options);
    this.#signIn = signIn;
    const done = new AbortController();
    const stop = () => done.abort();
    options.signal?.addEventListener("abort", stop);
    try {
      const { signal } = done;
      const finished = signIn.finished({ signal });
      const page = { mode: "url", message: "Sign in to use this server", url: signIn.url };
      const answer = elicit(this.rholet, this.name, page, { ...options, signal });
      const refused = answer.then((answer) => {
        if (answer.action !== "accept") throw new Error("the sign-in was cancelled");
        return finished;
      });
      await Promise.race([finished, refused]);
      this.#challenge = undefined;
    } finally {
      this.#signIn = undefined;
      options.signal?.removeEventListener("abort", stop);
      stop();
      await signIn.close().catch(() => {});
    }
  }

  /** Takes the address a browser on another machine ended up at. */
  paste(address: string) {
    if (!this.#signIn) throw new Error(`no sign-in to ${this.name} is waiting`);
    return this.#signIn.paste(address);
  }

  async #unauthorized(challenge: string, attempt: number, options: RequestOptions) {
    const auth = "auth" in this.config ? this.config.auth?.type : undefined;
    if (attempt > MAX_SIGN_INS) throw new Error("the server keeps refusing the sign-in");
    if (auth && auth !== "oauth") {
      if (attempt > 1) throw new Error("the server refuses the configured credentials");
      return this.#restart();
    }
    if (!options.callId) throw new SignInRequired(this.name);
    await this.signIn(challenge, options);
    if (!challenge.includes("insufficient_scope")) await this.#restart();
  }

  async #restart() {
    await this.disconnect();
    await this.connect();
  }

  /** Passes on what the server sends about a request while it runs. */
  #follow(key: string, options: RequestOptions) {
    const { callId } = options;
    if (options.progress) this.#progress.set(key, ({ message, progress, total }) => {
      options.progress!(`${message ?? "progress"}${total ? ` (${progress}/${total})` : ""}\n`);
    });
    if (options.stream) this.#streams.set(key, options.stream);
    if (callId) this.#calls.add(callId);
    return {
      dispose: () => {
        this.#progress.delete(key);
        this.#streams.delete(key);
        if (callId) this.#calls.delete(callId);
      },
    };
  }

  /** Sends a request and does what the server asks for on the way to the result. */
  async request(method: string, params: Record<string, any> = {}, options: RequestOptions = {}): Promise<any> {
    const { signal, fresh, timeoutMs, headers } = options;
    const key = `${this.#nextKey++}`;
    const following = this.#follow(key, options);
    let [signIns, rounds, relisted, extra] = [0, 0, false, {}];
    try {
      for (;;) {
        const connection = await this.connect();
        const outcome = await connection.request(method, { ...params, ...extra }, { signal, key, fresh, timeoutMs, headers });
        if ("unauthorized" in outcome) {
          await this.#unauthorized(outcome.unauthorized, ++signIns, options);
          continue;
        }
        if ("error" in outcome) {
          const { error } = outcome;
          if (error.code === HEADER_MISMATCH && method === "tools/call" && !relisted) {
            relisted = true;
            await this.list("tools/list", "tools", { fresh: true, signal });
            continue;
          }
          if (error.code === URL_ELICITATION_REQUIRED && ++rounds <= MAX_INPUT_ROUNDS) {
            if (await this.#openPages(error.data?.elicitations ?? [], options)) continue;
          }
          throw new RequestFailure(error);
        }
        const { result } = outcome;
        if (isFinal(method, result)) return result;
        if (++rounds > MAX_INPUT_ROUNDS) throw new Error(`${method} keeps asking for input`);
        extra = await this.answer(result, options);
      }
    } finally {
      following.dispose();
    }
  }

  /** Collects what a result with `input_required` asks for, as parameters of the next request. */
  async answer(result: any, options: { callId?: string; signal?: AbortSignal }) {
    const extra: Record<string, any> = {};
    if (result.requestState !== undefined) extra.requestState = result.requestState;
    if (result.inputRequests) {
      extra.inputResponses = {};
      for (const [id, request] of Object.entries<any>(result.inputRequests)) {
        if (request.method !== "elicitation/create") throw new Error(`the server asks for ${request.method}, which is not supported`);
        extra.inputResponses[id] = await elicit(this.rholet, this.name, request.params, options);
      }
    }
    return extra;
  }

  /** Before 2026-07-28 a server announces the pages of an unfinished request in an error. */
  async #openPages(pages: any[], options: RequestOptions) {
    const finished = new Set<string>();
    const wake = new Set<() => void>();
    const listening = this.onNotification((method, params) => {
      if (method !== "notifications/elicitation/complete") return;
      finished.add(params.elicitationId);
      for (const resolve of wake) resolve();
    });
    try {
      for (const page of pages) {
        const { action } = await elicit(this.rholet, this.name, { ...page, mode: "url" }, options);
        if (action !== "accept") return false;
      }
      const waiting = async () => {
        while (!pages.every((page) => finished.has(page.elicitationId))) {
          await new Promise<void>((resolve) => wake.add(resolve));
        }
      };
      if (pages.length > 0) await Promise.race([waiting(), this.rholet.sleep(60_000, options)]);
      return pages.length > 0;
    } finally {
      listening.dispose();
    }
  }

  /** All pages of a list. */
  async list(method: string, key: string, options: RequestOptions = {}, params: object = {}): Promise<any[]> {
    const items: any[] = [];
    let cursor: string | undefined;
    for (let page = 0; page < MAX_PAGES; page++) {
      const result = await this.request(method, cursor === undefined ? params : { ...params, cursor }, options);
      items.push(...(result[key] ?? []));
      cursor = result.nextCursor ?? undefined;
      if (cursor === undefined) return items;
    }
    throw new Error(`${method} does not end after ${MAX_PAGES} pages`);
  }
}
