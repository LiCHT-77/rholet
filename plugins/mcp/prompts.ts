import type { Disposable, ElicitationProperty } from "@rholet/sdk";
import { toBlock } from "./content";
import { elicit } from "./elicitation";
import { complete } from "./resources";
import type { Server } from "./server";

/** `a "b c" key=value` as a list, with quotes removed. */
const words = (text: string) =>
  [...text.matchAll(/(?:[^\s"]|"(?:[^"\\]|\\.)*")+/g)].map(([word]) =>
    word.replace(/"((?:[^"\\]|\\.)*)"/g, (_, quoted: string) => quoted.replace(/\\(.)/g, "$1")),
  );

/** `key=value` sets an argument by name; other words fill the remaining ones in order. */
const parseArguments = (text: string, declared: any[]) => {
  const values: Record<string, string> = {};
  const rest: string[] = [];
  for (const word of words(text)) {
    const at = word.indexOf("=");
    if (declared.some(({ name }) => name === word.slice(0, at))) values[word.slice(0, at)] = word.slice(at + 1);
    else rest.push(word);
  }
  const open = declared.filter(({ name }) => !(name in values));
  open.forEach(({ name }, i) => {
    const value = i === open.length - 1 ? rest.slice(i).join(" ") : rest[i];
    if (value) values[name] = value;
  });
  return values;
};

/** Offers the prompts of a server as slash commands. */
export class Prompts {
  #registered: Disposable[] = [];
  constructor(readonly server: Server) {}

  get count() {
    return this.#registered.length;
  }

  clear() {
    for (const registration of this.#registered) registration.dispose();
    this.#registered = [];
  }

  async refresh() {
    const { server } = this;
    const prompts = server.offers.prompts ? await server.list("prompts/list", "prompts") : [];
    this.clear();
    const taken = new Set(server.rholet.commands.list().map((command) => command.name));
    for (const prompt of prompts) {
      const name = `${server.name}:${prompt.name}`.replace(/\s+/g, "_");
      if (taken.has(name)) {
        server.rholet.log.warn(`the command /${name} exists already`);
        continue;
      }
      taken.add(name);
      const usage = (prompt.arguments ?? []).map((a: any) => (a.required ? `<${a.name}>` : `[${a.name}]`));
      this.#registered.push(
        server.rholet.commands.register({
          name,
          description: [prompt.description ?? prompt.title, ...usage].filter(Boolean).join(" "),
          run: (args, { signal }) => this.#run(prompt, args, signal),
        }),
      );
    }
  }

  async #run(prompt: any, text: string, signal: AbortSignal) {
    const { server } = this;
    const declared: any[] = prompt.arguments ?? [];
    const values = parseArguments(text, declared);
    const missing = declared.filter(({ name, required }) => required && !values[name]);
    if (missing.length > 0) {
      const properties: Record<string, ElicitationProperty> = {};
      for (const { name, title, description } of missing) {
        const ref = { type: "ref/prompt", name: prompt.name };
        const { values: choices, more } = await complete(server, ref, name, "", values, { signal });
        const suggestions = choices.length > 0 ? `For example ${choices.slice(0, 5).join(", ")}` : undefined;
        const about = { title: title ?? name, description: [description, more && suggestions].filter(Boolean).join(". ") };
        properties[name] = { type: "string", ...about, ...(choices.length > 0 && !more && { enum: choices }) };
      }
      const requestedSchema = { type: "object", properties, required: missing.map(({ name }) => name) };
      const answer = await elicit(server.rholet, server.name, { message: `/${prompt.name}`, requestedSchema }, { signal });
      if (answer.action !== "accept") return "cancelled";
      for (const [name, value] of Object.entries(answer.content ?? {})) values[name] = String(value);
    }
    const params = { name: prompt.name, ...(declared.length > 0 && { arguments: values }) };
    const { messages = [] } = await server.request("prompts/get", params, { signal });
    const parts = messages.map(({ role, content }: any) => {
      const block = toBlock(content);
      const shown = block.type === "text" ? block.text : `[${block.type}; it cannot be part of a command]`;
      return role === "assistant" ? `Assistant: ${shown}` : shown;
    });
    return { prompt: parts.join("\n\n") };
  }
}
