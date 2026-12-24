import { type ChatMessage, type ToolCall, type Turn, definePlugin } from "@rholet/sdk";

const TITLE_LENGTH = 60;

export default definePlugin((rholet) => {
  const { max_steps = 200, max_retries = 5, retry_base_ms = 1000 } = rholet.config;

  const generate = async (turn: Turn): Promise<ChatMessage> => {
    for (let attempt = 0; ; attempt++) {
      try {
        const { system, messages } = await turn.context();
        return await turn.generate({ system, messages, tools: rholet.tools.list() });
      } catch (error: any) {
        if (!error.retryable || attempt >= max_retries) throw error;
        const delay = retry_base_ms * 2 ** attempt;
        rholet.ui.notify(`${error.message}; retrying in ${delay / 1000}s`, "warning");
        await rholet.sleep(delay, { signal: turn.signal });
      }
    }
  };

  const runTools = async (turn: Turn, calls: ToolCall[]) => {
    const parallel = new Set(rholet.tools.list().filter((tool) => tool.parallel).map((tool) => tool.name));
    let batch: Promise<unknown>[] = [];
    for (const call of calls) {
      if (!parallel.has(call.name)) {
        await Promise.all(batch);
        batch = [];
        await turn.runTool(call);
      } else {
        batch.push(turn.runTool(call));
      }
    }
    await Promise.all(batch);
  };

  /** Calls without a result: those of the newest response, or those a restart left behind. */
  const openCalls = (turn: Turn): ToolCall[] => {
    const messages = turn.messages();
    const last = messages.findLastIndex((message) => message.role === "assistant");
    const response = messages[last];
    if (response?.role !== "assistant") return [];
    const results = messages[last + 1];
    const done = new Set(results?.role === "tool" ? results.results.map((result) => result.call_id) : []);
    return response.blocks.filter((block) => block.type === "tool_call").filter((call) => !done.has(call.id));
  };

  const setTitle = (turn: Turn) => {
    const first = turn.messages().find((message) => message.role === "user");
    const text = first?.blocks.find((block) => block.type === "text")?.text.trim().split("\n")[0];
    if (text) rholet.updateSession({ title: [...text].slice(0, TITLE_LENGTH).join("") });
  };

  rholet.loop.register({
    async run(turn) {
      if (!rholet.session.title) setTitle(turn);
      await runTools(turn, openCalls(turn));
      for (let step = 0; step < max_steps; step++) {
        const message = await generate(turn);
        const calls = openCalls(turn);
        await runTools(turn, calls);
        if (message.stop_reason === "max_tokens") {
          rholet.ui.notify("the response was cut off at the output token limit", "warning");
        }
        const steered = await turn.takeQueued();
        if (calls.length === 0 && steered === 0) return;
      }
      rholet.ui.notify(`stopped after ${max_steps} steps`, "warning");
    },
  });
});
