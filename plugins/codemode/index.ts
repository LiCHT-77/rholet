import { definePlugin } from "@rholet/sdk";

type Mode = "on" | "only" | "off";

const DESCRIPTION = [
  "Run JavaScript in a sandbox: `script` is the raw body of an async function. Tools are `await tools.<name>(args)`; calls resolve to JSON values (or text) and reject on failure. Only what you `return` or `text()` comes back, so filter, join and count inside the script. There are no Node or browser APIs (`process`, `require`, `fs`, `fetch`, timers); use tools for files, commands and the network.",
  "Before first use, `return await api(...)` shows namespaces, tool signatures, or matches for `{ query: \"what you want to do\", namespace? }`.",
  "Also: `console.log()`, `image(dataUrlOrImageBlock)`, `exit()`, `store(key, value)`/`load(key)` across calls, optional first line `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`.",
].join("\n");

// Azure OpenAI rejects tool descriptions over 1024 characters.
const MAX_DESCRIPTION_CHARS = 1000;

const jsName = (name: string) => {
  const identifier = [...name]
    .map((char, index) => (/^[A-Za-z0-9_$]$/.test(char) && (index > 0 || /^[A-Za-z_$]$/.test(char)) ? char : "_"))
    .join("");
  return identifier || "_";
};

export default definePlugin((rholet) => {
  const mode: Mode = rholet.config.mode ?? "on";
  if (!["on", "only", "off"].includes(mode)) throw new Error(`invalid codemode mode ${mode}`);

  if (mode !== "off") {
    rholet.tools.register({
      name: "codemode",
      description: DESCRIPTION,
      parameters: {
        type: "object",
        properties: {
          script: {
            type: "string",
            description: "The async JavaScript function body to run in the sandbox.",
          },
        },
        required: ["script"],
        additionalProperties: false,
      },
      permission: () => ({ kind: "none", title: "codemode script" }),
      run: async ({ script }, { signal }) => {
        const result: any = await rholet.codemode.run({ script }, { signal });
        return { content: result.content, is_error: result.is_error };
      },
    });
  }

  rholet.hooks.on("model.prepare", (payload) => {
    if (mode === "off") return undefined;
    const hasCodemode = payload.tools.some((tool) => tool.name === "codemode");
    if (mode !== "only" && !hasCodemode) return undefined;
    const direct: string[] = [];
    const namespaces = new Map<string, number>();
    for (const tool of rholet.tools.list().filter((tool) => tool.name !== "codemode")) {
      const parts = tool.name.split("__");
      if (parts[0] === "mcp" && parts.length > 2) {
        const namespace = `mcp__${parts[1]}`;
        namespaces.set(namespace, (namespaces.get(namespace) ?? 0) + 1);
        continue;
      }
      const alias = jsName(tool.name);
      direct.push(alias === tool.name ? `\`${alias}\`` : `\`${alias}\` (\`${tool.name}\`)`);
    }
    const scriptable = [...direct, ...[...namespaces].map(([name, count]) => `\`${name}\` (${count} tools)`)].join(
      ", ",
    );
    const fullGuidance = `\n\nScript-callable tools: ${scriptable}.`;
    const fallbackGuidance = "\n\nDiscover script-callable tools with `return await api(...)`.";
    const emptyGuidance = "\n\nNo other tools are currently scriptable.";
    const tools = payload.tools
      .filter((tool) => mode !== "only" || tool.name === "codemode")
      .map((tool) => {
        if (tool.name !== "codemode") return tool;
        const guidance = !scriptable
          ? emptyGuidance
          : tool.description.length + fullGuidance.length <= MAX_DESCRIPTION_CHARS
            ? fullGuidance
            : fallbackGuidance;
        return { ...tool, description: `${tool.description}${guidance}` };
      });
    return { tools };
  });
});
