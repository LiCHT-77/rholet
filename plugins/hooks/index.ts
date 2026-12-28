import { type Hooks, definePlugin } from "@rholet/sdk";

interface ShellHook {
  /** A hook name such as `tool.before`, or an event type such as `approval.requested`. */
  on: string;
  /** Only for this tool. */
  tool?: string;
  command: string;
  timeout_seconds?: number;
}

const HOOKS: (keyof Hooks)[] = [
  "command.before",
  "prompt.submit",
  "turn.before",
  "turn.after",
  "model.prepare",
  "model.before",
  "tool.before",
  "tool.access",
  "tool.after",
];
const DENIED = 2;

export default definePlugin((rholet) => {
  const hooks: ShellHook[] = rholet.config.hooks ?? [];

  const run = async ({ command, timeout_seconds = 60 }: ShellHook, payload: object, signal?: AbortSignal) => {
    const result = await rholet.process.run({
      shell: command,
      input: JSON.stringify({ session_id: rholet.session.id, cwd: rholet.session.cwd, ...payload }),
      timeoutMs: timeout_seconds * 1000,
      signal,
    });
    if (result.code === DENIED) return { deny: result.stderr.trim() || `denied by ${command}` };
    if (result.code !== 0) {
      const reason = result.timedOut ? "timed out" : `exited with ${result.code}`;
      rholet.ui.notify(`hook ${command} ${reason}: ${result.stderr.trim()}`, "warning");
      return undefined;
    }
    const output = result.stdout.trim();
    if (!output.startsWith("{")) return undefined;
    return JSON.parse(output);
  };

  for (const hook of hooks) {
    const applies = (payload: any) => !hook.tool || hook.tool === payload.name;
    const name = HOOKS.find((known) => known === hook.on);
    if (name) {
      rholet.hooks.on(name, (payload, { signal }) =>
        applies(payload) ? run(hook, { hook: name, ...payload }, signal) : undefined,
      );
    } else {
      rholet.events.on(hook.on, async (event) => void (await run(hook, { hook: hook.on, event })));
    }
  }
});
