import { type SessionConnection, definePlugin } from "@rholet/sdk";

/** The questions of a child that wait for an answer in this session. */
class Forwarded {
  readonly #open = new Map<string, AbortController>();

  constructor(private readonly forward: (question: any, signal: AbortSignal) => Promise<void>) {}

  add(question: any) {
    if (this.#open.has(question.id)) return;
    const answered = new AbortController();
    this.#open.set(question.id, answered);
    this.forward(question, answered.signal).catch(() => {});
  }

  settle(id: string) {
    this.#open.get(id)?.abort();
  }

  /** Catches up with the questions that are still open after events were missed. */
  replace(questions: any[]) {
    const waiting = new Set(questions.map(({ id }) => id));
    for (const [id, answered] of this.#open) if (!waiting.has(id)) answered.abort();
    for (const question of questions) this.add(question);
  }

  close() {
    for (const answered of this.#open.values()) answered.abort();
  }
}

export default definePlugin((rholet) => {
  const { max_depth = 1, model: childModel, effort: childEffort } = rholet.config;
  if (rholet.session.depth >= max_depth) return;

  /** Shows the child's approvals in this session, where the user is looking. */
  const forwardApproval = async (child: SessionConnection, approval: any, label: string, signal: AbortSignal) => {
    const decision = await rholet.approvals.request(
      { title: `[${label}] ${approval.title}`, detail: approval.detail, reason: approval.reason },
      { signal },
    );
    await child.call("approval.respond", { approval_id: approval.id, decision }).catch(() => {});
  };

  /** Shows the child's input requests in this session, where the user is looking. */
  const forwardElicitation = async (
    child: SessionConnection,
    elicitation: any,
    label: string,
    fallbackLabel: string,
    signal: AbortSignal,
  ) => {
    const { requested_schema, url } = elicitation;
    const request = (message: string) =>
      rholet.elicitations.request(url ? { message, url } : { message, requested_schema }, { signal });
    let answer;
    try {
      answer = await request(`[${label}] ${elicitation.message}`);
    } catch (error) {
      if (signal.aborted) throw error;
      answer = await request(`[subagent ${fallbackLabel}] ${elicitation.message}`);
    }
    await child.call("elicitation.respond", { elicitation_id: elicitation.id, ...answer }).catch(() => {});
  };

  rholet.tools.register({
    name: "task",
    description:
      "Give a self-contained task to a subagent that starts with an empty conversation and the same tools. " +
      "It returns its final message only. Use it for broad searches and for independent work that can run in " +
      "parallel. State everything it needs to know and what it should report.",
    parameters: {
      type: "object",
      properties: {
        description: { type: "string", description: "Three to six words that name the task" },
        prompt: { type: "string", description: "The complete instructions" },
      },
      required: ["description", "prompt"],
      additionalProperties: false,
    },
    parallel: true,
    permission: ({ description }) => ({ kind: "none", title: `task: ${description}` }),
    async run({ description, prompt }, { signal, output }) {
      const { session_id } = await rholet.sessions.create({
        cwd: rholet.session.cwd,
        model: childModel ?? rholet.session.model,
        effort: childEffort ?? rholet.session.effort,
        title: description,
        parent: rholet.session.id,
      });
      output(`session ${session_id}\n`);
      const child = await rholet.sessions.connect(session_id);
      const settled = new AbortController();
      const stop = () => settled.abort();
      signal.addEventListener("abort", stop);
      try {
        await child.call("session.subscribe");
        const watch = async () => {
          const approvals = new Forwarded((approval, signal) => forwardApproval(child, approval, description, signal));
          const elicitations = new Forwarded((elicitation, signal) =>
            forwardElicitation(child, elicitation, description, session_id, signal),
          );
          try {
            for await (const event of child.events({ signal: settled.signal })) {
              if (event.type === "tool.started") output(`${event.run.title}\n`);
              if (event.type === "approval.resolved") approvals.settle(event.approval_id);
              if (event.type === "approval.requested") approvals.add(event.approval);
              if (event.type === "elicitation.resolved") elicitations.settle(event.elicitation_id);
              if (event.type === "elicitation.requested") elicitations.add(event.elicitation);
              if (event.type === "events.lagged") {
                const { state } = await child.call("session.subscribe");
                approvals.replace(state.approvals);
                elicitations.replace(state.elicitations);
              }
            }
          } finally {
            approvals.close();
            elicitations.close();
          }
        };
        const watching = watch().catch(() => {});
        await child.call("session.prompt", { text: prompt });
        const { outcome, text } = await child.call("session.wait", {}, { signal });
        settled.abort();
        await watching;
        if (outcome?.type === "failed") throw new Error(`the subagent failed: ${outcome.error}`);
        if (outcome?.type !== "completed") throw new Error(`the subagent was ${outcome?.type ?? "stopped"}`);
        return text || "(the subagent returned no text)";
      } finally {
        settled.abort();
        signal.removeEventListener("abort", stop);
        child.close();
        await rholet.sessions.stop(session_id).catch(() => {});
      }
    },
  });
});
