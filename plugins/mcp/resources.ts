import type { Block, Rholet } from "@rholet/sdk";
import { resourceBlock } from "./content";
import { EVENTS } from "./events";
import type { Server } from "./server";
import type { Skills } from "./skills";

/** What a server is asked to report on its own, across the core protocol and its extensions. */
export class Watch {
  readonly resources = new Set<string>();
  readonly #tasks = new Set<string>();
  #current?: AbortController;

  constructor(readonly server: Server) {}

  #filter() {
    const { offers } = this.server;
    return {
      ...(offers.tools?.listChanged && { toolsListChanged: true }),
      ...(offers.prompts?.listChanged && { promptsListChanged: true }),
      ...(offers.resources?.listChanged && { resourcesListChanged: true }),
      ...(this.resources.size > 0 && { resourceSubscriptions: [...this.resources] }),
      ...(this.server.extension(EVENTS)?.listChanged && { eventsListChanged: true }),
      ...(this.#tasks.size > 0 && { taskIds: [...this.#tasks] }),
    };
  }

  stop() {
    this.#current?.abort();
    this.#current = undefined;
  }

  /** Opens a stream with the current filter, and closes the earlier one after that. */
  restart() {
    if (!this.server.modern) return;
    const previous = this.#current;
    const notifications = this.#filter();
    this.#current = undefined;
    if (Object.keys(notifications).length > 0) {
      const current = new AbortController();
      this.#current = current;
      this.#listen(notifications, current.signal).catch((error) => {
        if (!current.signal.aborted) this.server.rholet.log.warn(`[${this.server.name}] subscriptions:`, error);
      });
    }
    previous?.abort();
  }

  async #listen(notifications: object, signal: AbortSignal) {
    const { server } = this;
    for (let failures = 0; !signal.aborted && server.connection; ) {
      const since = Date.now();
      try {
        await server.request("subscriptions/listen", { notifications }, { signal, timeoutMs: 0 });
      } catch (error: any) {
        if (signal.aborted) return;
        if (error.code === -32601 || error.code === -32602) throw error;
      }
      failures = Date.now() - since > 60_000 ? 0 : failures + 1;
      await server.rholet.sleep(Math.min(60_000, 1000 * 2 ** failures) * (0.75 + Math.random() / 2), { signal });
      await server.onConnect();
      return;
    }
  }

  /** Asks for status notifications, which only shorten the wait for the next poll. */
  setTask(id: string, watch: boolean) {
    if (watch) this.#tasks.add(id);
    else this.#tasks.delete(id);
    this.restart();
  }

  async set(uri: string, watch: boolean) {
    if (watch === this.resources.has(uri)) return;
    if (!this.server.modern) await this.server.request(watch ? "resources/subscribe" : "resources/unsubscribe", { uri });
    if (watch) this.resources.add(uri);
    else this.resources.delete(uri);
    this.restart();
  }

  /** Asks a new connection for what the earlier one reported. */
  async resume() {
    if (this.server.modern) return this.restart();
    for (const uri of [...this.resources]) {
      try {
        await this.server.request("resources/subscribe", { uri });
      } catch (error: any) {
        this.resources.delete(uri);
        this.server.rholet.ui.notify(`MCP server ${this.server.name} no longer reports changes of ${uri}: ${error.message}`, "warning");
      }
    }
  }
}

const describe = (item: any) => {
  const about = [item.title ?? item.name, item.mimeType, item.size && `${item.size} bytes`, item.description];
  return `- ${item.uri ?? item.uriTemplate}: ${about.filter(Boolean).join(", ")}`;
};

/** Tools with which the model uses the resources of all servers. */
export const registerResourceTools = (
  rholet: Rholet,
  find: (name: string) => Server,
  watches: Map<string, Watch>,
  skills: Skills,
) => {
  const server = { type: "string", description: "Name of the MCP server" };
  const access = (action: string) => (input: any) =>
    ({ kind: "other", title: `${input.server}: ${action} ${input.uri ?? ""}`.trim() }) as const;

  const registrations = [
    rholet.tools.register({
      name: "mcp__list_resources",
      description: "List the resources and resource templates that an MCP server offers. Read one with mcp__read_resource.",
      parameters: { type: "object", properties: { server }, required: ["server"], additionalProperties: false },
      parallel: true,
      permission: access("list resources"),
      async run(input, { signal, callId }) {
        const from = find(input.server);
        const options = { signal, callId };
        const resources = await from.list("resources/list", "resources", options);
        const templates = await from.list("resources/templates/list", "resourceTemplates", options).catch((error) => {
          if (error.code === -32601) return [];
          throw error;
        });
        const sections = [
          resources.length > 0 && `Resources:\n${resources.map(describe).join("\n")}`,
          templates.length > 0 && `Templates (RFC 6570):\n${templates.map(describe).join("\n")}`,
        ];
        return sections.filter(Boolean).join("\n\n") || "The server lists no resources.";
      },
    }),
    rholet.tools.register({
      name: "mcp__read_resource",
      description: "Read a resource of an MCP server by its URI. Fill in a template before using it.",
      parameters: {
        type: "object",
        properties: { server, uri: { type: "string" } },
        required: ["server", "uri"],
        additionalProperties: false,
      },
      parallel: true,
      permission: access("read"),
      async run({ server, uri }, { signal, callId, output }) {
        const options = { signal, callId, progress: output };
        const contents = await skills.read(find(server), uri, options);
        const several = contents.length > 1;
        return {
          content: contents.flatMap((part: any): Block[] => [
            ...(several ? [{ type: "text" as const, text: `${part.uri}:` }] : []),
            resourceBlock(part),
          ]),
        };
      },
    }),
    rholet.tools.register({
      name: "mcp__watch_resource",
      description:
        "Start or stop watching a resource of an MCP server. When a watched resource changes, you are told so " +
        "before your next step and can read it again.",
      parameters: {
        type: "object",
        properties: { server, uri: { type: "string" }, watch: { type: "boolean" } },
        required: ["server", "uri", "watch"],
        additionalProperties: false,
      },
      permission: access("watch"),
      async run({ server, uri, watch }) {
        const from = find(server);
        if (!from.offers.resources?.subscribe) throw new Error(`${server} does not report changes of resources`);
        await watches.get(server)!.set(uri, watch);
        return watch ? `Watching ${uri}.` : `No longer watching ${uri}.`;
      },
    }),
    rholet.tools.register({
      name: "mcp__complete",
      description:
        "Ask an MCP server for values that fit an argument of one of its prompts or a variable of one of its " +
        "resource templates.",
      parameters: {
        type: "object",
        properties: {
          server,
          prompt: { type: "string", description: "Name of the prompt, unless `template` is given" },
          template: { type: "string", description: "The resource template, unless `prompt` is given" },
          argument: { type: "string" },
          value: { type: "string", description: "What is known of the value so far" },
          others: { type: "object", additionalProperties: { type: "string" }, description: "Arguments already decided" },
        },
        required: ["server", "argument", "value"],
        additionalProperties: false,
      },
      parallel: true,
      permission: access("complete"),
      async run({ server, prompt, template, argument, value, others }, { signal, callId }) {
        const ref = template ? { type: "ref/resource", uri: template } : { type: "ref/prompt", name: prompt };
        const { values, more } = await complete(find(server), ref, argument, value, others, { signal, callId });
        return `${values.join("\n") || "no suggestions"}${more ? "\n(there are more)" : ""}`;
      },
    }),
  ];
  return { dispose: () => registrations.forEach((registration) => registration.dispose()) };
};

export const complete = async (
  server: Server,
  ref: object,
  name: string,
  value: string,
  others: Record<string, string> | undefined,
  options: { signal?: AbortSignal; callId?: string },
): Promise<{ values: string[]; more: boolean }> => {
  if (!server.offers.completions) return { values: [], more: false };
  const context = others && Object.keys(others).length > 0 ? { context: { arguments: others } } : {};
  const { completion } = await server.request(
    "completion/complete",
    { ref, argument: { name, value }, ...context },
    options,
  );
  return { values: completion?.values ?? [], more: completion?.hasMore === true };
};
