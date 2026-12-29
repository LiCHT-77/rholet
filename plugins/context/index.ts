import { type Block, type ModelMessage, definePlugin } from "@rholet/sdk";

const SYSTEM = `You are Rholet, a coding agent working in the user's project through tools.

- Read the relevant code before changing it, and follow the conventions you find.
- Make the smallest change that fully solves the task, then check that it works by running it.
- When a command or edit fails, find out why before trying something else.
- Report what you did and what you verified. Say so when something is unverified or incomplete.`;

const SUMMARIZE = `Summarize the conversation below so that work can continue from the summary alone.
Keep: the user's requests and constraints in their words, decisions and their reasons, files touched and
their current state, commands that matter, errors not yet fixed, and the next steps. Leave out pleasantries
and superseded details. Write only the summary.`;

const IMAGE_TOKENS = 1500;

interface Compaction {
  summary: string;
  /** The last message the summary covers, together with its tool results. */
  covers_until: string;
}

const estimateText = (text: string) => {
  const wide = text.match(/[^\x00-\x7f]/g)?.length ?? 0;
  return (text.length - wide) / 4 + wide * 0.8;
};

const estimateBlock = (block: Block): number => {
  switch (block.type) {
    case "image":
      return IMAGE_TOKENS;
    case "tool_call":
      return estimateText(JSON.stringify(block.input));
    default:
      return estimateText(block.text);
  }
};

const blocksOf = (message: ModelMessage) =>
  message.role === "tool" ? message.results.flatMap((result) => result.content) : message.blocks;

const messageKey = (message: ModelMessage) =>
  message.role === "tool" ? `tool:${message.results.map((result) => result.call_id).join(",")}` : message.id;

const estimateMessages = (messages: ModelMessage[], cache: Map<string, number>) =>
  messages.reduce((total, message) => {
    const key = messageKey(message);
    const cached = cache.get(key);
    if (cached !== undefined) return total + cached;
    const cost = blocksOf(message).reduce((sum, block) => sum + estimateBlock(block), 0);
    if (key !== "summary") cache.set(key, cost);
    return total + cost;
  }, 0);

const render = (message: ModelMessage) => {
  const text = blocksOf(message)
    .map((block) => {
      if (block.type === "text") return block.text;
      if (block.type === "tool_call") return `[calls ${block.name} ${JSON.stringify(block.input)}]`;
      return block.type === "image" ? "[image]" : "";
    })
    .filter(Boolean)
    .join("\n");
  return `<${message.role}>\n${text.length > 8000 ? `${text.slice(0, 4000)}\n[...]\n${text.slice(-4000)}` : text}\n</${message.role}>`;
};

export default definePlugin((rholet) => {
  const estimates = new Map<string, number>();
  const {
    system_prompt = SYSTEM,
    max_tokens: configuredMaxTokens,
    context_tokens = {},
    output_reserve_tokens = 32_000,
    keep_tokens = 20_000,
    instruction_files = ["AGENTS.md"],
  } = rholet.config;

  const modelContextTokens = () => {
    const model = rholet.session.model ?? "";
    const provider = model.split("/")[0] ?? "";
    const configured = context_tokens[model] ?? context_tokens[provider] ?? context_tokens["*"];
    if (typeof configured === "number") return configured;
    const lower = model.toLowerCase();
    if (lower.includes("claude")) return 200_000;
    if (lower.includes("gpt") || lower.includes("o1") || lower.includes("o3") || lower.includes("o4")) return 128_000;
    return 180_000;
  };

  const instructions = async () => {
    const directories = [rholet.paths.config];
    const project: string[] = [];
    for (let dir = rholet.session.cwd; ; dir = dir.slice(0, dir.lastIndexOf("/")) || "/") {
      project.unshift(dir);
      if (await rholet.fs.stat(`${dir}/.git`)) break;
      if (dir === "/") {
        project.splice(0, project.length, rholet.session.cwd);
        break;
      }
    }
    const found: string[] = [];
    for (const dir of [...directories, ...project]) {
      for (const name of instruction_files) {
        const path = `${dir}/${name}`;
        if (await rholet.fs.stat(path)) {
          found.push(`<instructions path="${path}">\n${await rholet.fs.readText(path)}\n</instructions>`);
        }
      }
    }
    return found;
  };

  const visible = (messages: ModelMessage[], covered = false): ModelMessage[] => {
    const compaction = rholet.state.get<Compaction>("compaction");
    if (!compaction) return messages;
    const text = `Summary of the conversation so far:\n\n${compaction.summary}`;
    const summary: ModelMessage = { role: "user", id: "summary", blocks: [{ type: "text", text }] };
    const last = messages.findIndex((message) => message.role !== "tool" && message.id === compaction.covers_until);
    const rest = last < 0 ? messages : messages.slice(messages[last + 1]?.role === "tool" ? last + 2 : last + 1);
    if (covered) return [summary, ...rest];
    return last < 0 ? messages : [summary, ...rest];
  };

  /** Where a tail of about `keep` tokens begins. A result never loses the call it belongs to. */
  const tailStart = (messages: ModelMessage[], keep: number) => {
    let start = messages.length;
    let size = 0;
    for (let i = messages.length - 1; i > 0; i--) {
      size += estimateMessages([messages[i]], estimates);
      if (size > keep && start < messages.length) break;
      if (messages[i].role !== "tool") start = i;
    }
    return start;
  };

  const compact = async (covered: ModelMessage[], focus: string, signal: AbortSignal, turn_id?: string) => {
    let last: string | undefined;
    for (const message of covered) {
      if (message.role !== "tool" && message.id !== "summary") last = message.id;
    }
    if (covered.length < 2 || !last) return false;
    const answer = await rholet.model.complete(
      {
        system: focus ? `${SUMMARIZE}\nThe user asks to keep in particular: ${focus}` : SUMMARIZE,
        messages: [{ role: "user", id: "compact", blocks: [{ type: "text", text: covered.map(render).join("\n") }] }],
      },
      { signal, turn_id },
    );
    if (answer.stop_reason === "max_tokens") {
      throw new Error("the summary was cut off at the output token limit");
    }
    const summary = answer.blocks
      .filter((block) => block.type === "text")
      .map((block) => block.text)
      .join("\n");
    if (!summary.trim()) throw new Error("the model returned an empty summary");
    rholet.state.set("compaction", { summary, covers_until: last } satisfies Compaction);
    return true;
  };

  rholet.context.register({
    async build({ messages, covered, turn_id, tools, system_suffix }, { signal }) {
      const environment = `<environment>\nWorking directory: ${rholet.session.cwd}\nDate: ${new Date().toISOString().slice(0, 10)}\n</environment>`;
      const system = [system_prompt, environment, ...(await instructions())].join("\n\n");
      const budgetSystem = system + (system_suffix ?? "");
      const fixedOverhead =
        estimateText(budgetSystem) + estimateText(JSON.stringify(tools ?? rholet.tools.list())) + output_reserve_tokens;
      const contextLimit = modelContextTokens();
      if (configuredMaxTokens === undefined && fixedOverhead >= contextLimit) {
        throw new Error(
          `the fixed context overhead alone needs about ${Math.ceil(fixedOverhead)} tokens, but ${rholet.session.model} fits ${contextLimit}`,
        );
      }
      const budget = configuredMaxTokens ?? Math.max(1, contextLimit - fixedOverhead);
      const current = visible(messages, covered);
      if (estimateMessages(current, estimates) > budget) {
        try {
          if (await compact(current.slice(0, tailStart(current, keep_tokens)), "", signal, turn_id))
            rholet.ui.notify("compacted the conversation");
        } catch (error: any) {
          signal.throwIfAborted();
          rholet.ui.notify(`could not compact the conversation: ${error.message}`, "warning");
        }
      }
      const result = visible(messages, covered);
      if (configuredMaxTokens === undefined && estimateMessages(result, estimates) > budget) {
        throw new Error(
          `the conversation still needs about ${Math.ceil(estimateMessages(result, estimates))} tokens after compaction, but only ${Math.floor(budget)} fit in ${rholet.session.model}`,
        );
      }
      return {
        system,
        messages: result === messages ? null : result,
        reuse_messages: result === messages,
        covers_until: rholet.state.get<Compaction>("compaction")?.covers_until,
      };
    },
  });

  rholet.commands.register({
    name: "compact",
    description: "Summarize the conversation so far: /compact [what to keep]",
    run: async (args, { signal }) =>
      (await compact(visible(rholet.messages()), args.trim(), signal)) ? "compacted" : "nothing to compact yet",
  });
});
