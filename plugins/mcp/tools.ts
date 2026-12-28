import type { Block, Disposable, Rholet, ToolOutput } from "@rholet/sdk";
import { shows, toBlock } from "./content";
import type { RequestOptions, Server } from "./server";

const MAX_NAME = 64;

const hash = (text: string) => {
  let value = 2166136261;
  for (let i = 0; i < text.length; i++) value = Math.imul(value ^ text.charCodeAt(i), 16777619);
  return (value >>> 0).toString(36);
};

const cleanName = (name: string, limit: number) => name.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, limit);

/**
 * Gives original tool names model-safe public names. An assignment is never reused for another
 * original during the session, so a collision that appears later cannot rename an existing tool
 * out from under its permission rules or make one public name change servers.
 */
export class ToolNames {
  readonly #assigned = new Map<string, string>();
  readonly #owners = new Map<string, string>();

  names(names: string[], limit = Infinity) {
    const isChanged = (name: string) => Number(cleanName(name, limit) !== name);
    const safe = new Map<string, string>();
    for (const name of [...names].sort((a, b) => isChanged(a) - isChanged(b) || (a < b ? -1 : 1))) {
      const existing = this.#assigned.get(name);
      if (existing !== undefined) {
        safe.set(name, existing);
        continue;
      }
      const base = cleanName(name, limit);
      let chosen = base;
      for (let attempt = 0; this.#owners.has(chosen); attempt++) {
        const salt = attempt === 0 ? name : `${name}:${attempt}`;
        const suffix = `_${hash(salt)}`;
        chosen = `${base.slice(0, Math.max(0, limit - suffix.length))}${suffix}`;
      }
      this.#assigned.set(name, chosen);
      this.#owners.set(chosen, name);
      safe.set(name, chosen);
    }
    return safe;
  }
}

/** Names that models accept, by the original ones, for a fixed set that needs no stable identity. */
export const safeNames = (names: string[], limit = Infinity) => new ToolNames().names(names, limit);

export const toOutput = (rholet: Rholet, tool: any, result: any): ToolOutput => {
  const content = (result.content ?? []).map(toBlock);
  const isError = result.isError === true;
  if (tool.outputSchema && !isError) {
    const problem =
      result.structuredContent === undefined
        ? "the structured result is missing"
        : rholet.schema.validate(tool.outputSchema, result.structuredContent, "result");
    if (problem) content.unshift({ type: "text", text: `The server broke its own output schema: ${problem}` });
    if (problem) return { content, is_error: true };
  }
  const structured = result.structuredContent;
  /** The specification of MCP Apps keeps this value for the app when there is content for the model. */
  const isForApp = tool._meta?.ui?.resourceUri !== undefined && content.length > 0;
  if (structured !== undefined && !isForApp && !content.some((block: Block) => shows(block, structured))) {
    content.push({ type: "text", text: JSON.stringify(structured) });
  }
  return { content, is_error: isError };
};

export type CallTool = (server: Server, tool: any, input: any, options: RequestOptions) => Promise<any>;

/** Keeps the registered tools equal to what the server lists. */
export class Tools {
  readonly #registered = new Map<string, { spec: string; registration: Disposable }>();
  #listed: any[] = [];
  constructor(
    readonly server: Server,
    readonly call: CallTool,
    /** The server's part of the tool names. */
    readonly label: string,
    readonly names: ToolNames,
  ) {}

  #fullName = (tool: any) => `mcp__${this.label}__${tool.name}`;

  get count() {
    return this.#registered.size;
  }

  /** Also finds tools that are hidden from the model. */
  find(name: string) {
    return this.#listed.find((tool) => tool.name === name);
  }

  clear() {
    this.#listed = [];
    for (const { registration } of this.#registered.values()) registration.dispose();
    this.#registered.clear();
  }

  async refresh() {
    const { server } = this;
    const listed = server.offers.tools ? await server.list("tools/list", "tools") : [];
    this.#listed = listed;
    const visible = listed.filter((tool) => tool._meta?.ui?.visibility?.includes("model") ?? true);
    const names = this.names.names(visible.map(this.#fullName), MAX_NAME);
    const current = new Map(visible.map((tool) => [names.get(this.#fullName(tool))!, tool]));
    for (const [name, { spec, registration }] of this.#registered) {
      if (JSON.stringify(current.get(name)) === spec) continue;
      registration.dispose();
      this.#registered.delete(name);
    }
    for (const [name, tool] of current) {
      if (this.#registered.has(name)) continue;
      this.#registered.set(name, { spec: JSON.stringify(tool), registration: this.#register(name, tool) });
    }
  }

  #register(name: string, tool: any) {
    const { server } = this;
    const title = tool.title ?? tool.annotations?.title;
    return server.rholet.tools.register({
      name,
      description: [title, tool.description].filter(Boolean).join(": ") || tool.name,
      parameters: tool.inputSchema,
      parallel: tool.annotations?.readOnlyHint === true,
      permission: (input) => ({
        kind: "other",
        title: `${server.name}: ${tool.name}`,
        detail: JSON.stringify(input, null, 2),
      }),
      run: async (input, { signal, callId, output }) => {
        const result = await this.call(server, tool, input, { signal, callId, progress: output });
        return toOutput(server.rholet, tool, result);
      },
    });
  }
}
