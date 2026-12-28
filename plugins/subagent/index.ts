import { type SessionConnection, definePlugin } from "@rholet/sdk";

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
          const open = new Map<string, AbortController>();
          const openElicitations = new Map<string, AbortController>();
          const forward = (approval: any) => {
            if (open.has(approval.id)) return;
            const answered = new AbortController();
            open.set(approval.id, answered);
            forwardApproval(child, approval, description, answered.signal).catch(() => {});
          };
          const forwardForm = (elicitation: any) => {
            if (openElicitations.has(elicitation.id)) return;
            const answered = new AbortController();
            openElicitations.set(elicitation.id, answered);
            forwardElicitation(child, elicitation, description, session_id, answered.signal).catch(() => {});
          };
          try {
            for await (const event of child.events({ signal: settled.signal })) {
              if (event.type === "tool.started") output(`${event.run.title}\n`);
              if (event.type === "approval.resolved") open.get(event.approval_id)?.abort();
              if (event.type === "approval.requested") forward(event.approval);
              if (event.type === "elicitation.resolved") openElicitations.get(event.elicitation_id)?.abort();
              if (event.type === "elicitation.requested") forwardForm(event.elicitation);
              if (event.type === "events.lagged") {
                const { state } = await child.call("session.subscribe");
                const waiting = new Set(state.approvals.map((approval: any) => approval.id));
                for (const [id, answered] of open) if (!waiting.has(id)) answered.abort();
                state.approvals.forEach(forward);
                const waitingForms = new Set(state.elicitations.map((elicitation: any) => elicitation.id));
                for (const [id, answered] of openElicitations) if (!waitingForms.has(id)) answered.abort();
                state.elicitations.forEach(forwardForm);
              }
            }
          } finally {
            for (const answered of open.values()) answered.abort();
            for (const answered of openElicitations.values()) answered.abort();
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
