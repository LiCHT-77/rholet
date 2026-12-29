import { definePlugin } from "@rholet/sdk";

type Mode = "on" | "only" | "off";

const DESCRIPTION = `Run JavaScript in a sandbox: the \`script\` string is the raw body of an async function (not a code fence). Tools are \`await tools.<name>(args)\`; calls resolve to JSON values, or text for tools without an output type, and reject on failure. Only what you \`return\` or \`text()\` comes back, so filter, join and count inside the script. The sandbox is plain JavaScript without Node or browser APIs (no \`process\`, \`require\`, \`fs\`, \`fetch\` or timers): reach files, commands and the network through tools.
Before first use, \`return await api(...)\` shows APIs: a namespace, tools by name, or \`{ query: "what you want to do", namespace? }\` to search. Ask for everything you need in one call.
Also: \`console.log()\`, \`image(dataUrlOrImageBlock)\`, \`exit()\`, \`store(key, value)\`/\`load(key)\` across calls, an optional first line \`// @options: {"max_output_tokens": 10000, "timeout_ms": 60000}\`.`;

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
    const section = `\n\n## codemode\nUse the \`codemode\` tool for multi-step or repetitive tool work: call tools from one JavaScript script and return only the useful result. Script-callable tools: ${scriptable || "none"}. Use \`return await api(...)\` in a script for exact signatures, especially inside MCP namespaces.`;
    const patch: { tools?: typeof payload.tools; system_suffix?: string } = {};
    if (mode === "only") patch.tools = payload.tools.filter((tool) => tool.name === "codemode");
    if (hasCodemode) patch.system_suffix = `${payload.system_suffix}${section}`;
    return patch;
  });
});
