import type { Disposable, Rholet, ToolOutput } from "@rholet/sdk";
import { toBlock } from "./content";
import type { RequestOptions, Server } from "./server";

const MAX_NAME = 64;

const hash = (text: string) => {
  let value = 2166136261;
  for (let i = 0; i < text.length; i++) value = Math.imul(value ^ text.charCodeAt(i), 16777619);
  return (value >>> 0).toString(36);
};

/** Names that models accept. A name that had to be changed carries a hash, so that no two tools share one. */
export const toolName = (server: string, tool: string) => {
  const full = `mcp__${server}__${tool}`;
  const plain = full.replace(/[^a-zA-Z0-9_-]/g, "_");
  if (plain === full && plain.length <= MAX_NAME) return plain;
  const suffix = `_${hash(full)}`;
  return `${plain.slice(0, MAX_NAME - suffix.length)}${suffix}`;
};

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
  if (content.length === 0 && result.structuredContent !== undefined) {
    content.push({ type: "text", text: JSON.stringify(result.structuredContent) });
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
  ) {}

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
    const current = new Map(visible.map((tool) => [toolName(server.name, tool.name), tool]));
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
