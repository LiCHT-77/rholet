import type { Rholet } from "@rholet/sdk";
import { tell } from "./inbox";
import type { Watch } from "./resources";
import { type RequestOptions, RequestFailure, type Server } from "./server";
import { toOutput } from "./tools";

export const TASKS = "io.modelcontextprotocol/tasks";

const STATE = "tasks";
const DEFAULT_POLL_MS = 2000;
const MIN_POLL_MS = 100;
const MAX_FAILURES = 10;
const INVALID_PARAMS = -32602;

/** What is needed to go on with a task after a restart. */
interface Pending {
  server: string;
  tool: string;
}

/** Waits for the results of tool calls that a server finishes later. */
export class Tasks {
  readonly #following = new Set<string>();
  constructor(readonly rholet: Rholet) {}

  #pending(): Record<string, Pending> {
    return this.rholet.state.get(STATE) ?? {};
  }

  #forget(id: string) {
    const { [id]: _, ...others } = this.#pending();
    this.rholet.state.set(STATE, others);
  }

  /** Goes on with the tasks an earlier process of this session started, and tells the model how they end. */
  resume(server: Server, watch: Watch) {
    for (const [taskId, { server: owner, tool }] of Object.entries(this.#pending())) {
      if (owner !== server.name || this.#following.has(taskId)) continue;
      const about = `[A tool call from before a restart ended: ${tool} of the MCP server ${owner}]`;
      this.follow(server, watch, { name: tool }, { taskId, status: "working", pollIntervalMs: 0 }, {})
        .then((result) => {
          const { content } = toOutput(this.rholet, {}, result) as { content: { type: string; text?: string }[] };
          return content.map((block) => block.text ?? `[${block.type}]`).join("\n");
        })
        .catch((error) => `It failed: ${error.message}`)
        .then((text) => tell(this.rholet, `${about}\n${text}`))
        .catch((error) => this.rholet.log.warn(`[${owner}] task ${taskId}:`, error));
    }
  }

  async follow(server: Server, watch: Watch, tool: any, created: any, options: RequestOptions): Promise<any> {
    const { taskId } = created;
    this.#following.add(taskId);
    this.rholet.state.set(STATE, { ...this.#pending(), [taskId]: { server: server.name, tool: tool.name } });
    watch.setTask(taskId, true);
    try {
      return await this.#wait(server, created, options);
    } catch (error) {
      if (options.signal?.aborted) {
        server.request("tasks/cancel", { taskId }).catch((e) => this.rholet.log.warn(`[${server.name}] task ${taskId}:`, e));
      }
      throw error;
    } finally {
      watch.setTask(taskId, false);
      this.#following.delete(taskId);
      this.#forget(taskId);
    }
  }

  async #wait(server: Server, created: any, options: RequestOptions) {
    const { taskId } = created;
    const asked = new Map<string, AbortController>();
    let task = created;
    let pushed: any;
    let failure: Error | undefined;
    let wake = () => {};
    let told: string | undefined;
    let failures = 0;

    const listening = server.onNotification((method, params) => {
      if (method !== "notifications/tasks" || params.taskId !== taskId) return;
      pushed = params;
      wake();
    });
    const answer = async (key: string, request: any, signal: AbortSignal) => {
      const { inputResponses } = await server.answer({ inputRequests: { [key]: request } }, { ...options, signal });
      await server.request("tasks/update", { taskId, inputResponses });
      wake();
    };
    const ask = (requests: Record<string, any>) => {
      for (const [key, withdrawn] of asked) if (!(key in requests)) withdrawn.abort();
      for (const [key, request] of Object.entries(requests)) {
        if (asked.has(key)) continue;
        const withdrawn = new AbortController();
        asked.set(key, withdrawn);
        answer(key, request, withdrawn.signal).catch((error) => {
          if (withdrawn.signal.aborted) return;
          failure = error;
          wake();
        });
      }
    };
    const poll = async () => {
      try {
        task = await server.request("tasks/get", { taskId }, { signal: options.signal });
        failures = 0;
      } catch (error: any) {
        if (options.signal?.aborted || error.code === INVALID_PARAMS || ++failures > MAX_FAILURES) throw error;
      }
    };
    const pause = async () => {
      const ms = Math.max(MIN_POLL_MS, task.pollIntervalMs ?? DEFAULT_POLL_MS) * 2 ** failures;
      const timer = new AbortController();
      const stop = () => timer.abort();
      options.signal?.addEventListener("abort", stop);
      const woken = new Promise<void>((resolve) => (wake = resolve));
      try {
        await Promise.race([woken, this.rholet.sleep(ms, { signal: timer.signal })]);
      } finally {
        stop();
        options.signal?.removeEventListener("abort", stop);
      }
    };

    try {
      for (;;) {
        if (failure) throw failure;
        if (task.statusMessage && task.statusMessage !== told) options.progress?.(`${(told = task.statusMessage)}\n`);
        if (task.status === "completed") return task.result;
        if (task.status === "failed") {
          throw new RequestFailure(task.error ?? { code: 0, message: task.statusMessage ?? "the task failed" });
        }
        if (task.status === "cancelled") throw new Error(task.statusMessage ?? "the server cancelled the task");
        ask(task.status === "input_required" ? (task.inputRequests ?? {}) : {});
        await pause();
        if (pushed) [task, pushed] = [pushed, undefined];
        else await poll();
      }
    } finally {
      listening.dispose();
      for (const withdrawn of asked.values()) withdrawn.abort();
    }
  }
}
