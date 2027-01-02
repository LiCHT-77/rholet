import type { Block, Rholet } from "@rholet/sdk";
import { report } from "./inbox";
import type { Watch } from "./resources";
import { type RequestOptions, RequestFailure, type Server } from "./server";
import { toOutput } from "./tools";

export const TASKS = "io.modelcontextprotocol/tasks";

const STATE = "tasks";
const DEFAULT_POLL_MS = 2000;
const MIN_POLL_MS = 100;
const MAX_FAILURES = 10;
const INVALID_PARAMS = -32602;

const failureOf = ({ status, error, statusMessage }: any): Error | undefined => {
  if (status === "failed") return new RequestFailure(error ?? { code: 0, message: statusMessage ?? "the task failed" });
  if (status === "cancelled") return new Error(statusMessage ?? "the server cancelled the task");
};

/** What is needed to go on with a task after a restart. */
interface Pending {
  server: string;
  taskId: string;
  tool: string;
  /** The parts of the tool definition that shape its output for the model. */
  format?: { outputSchema?: any; _meta?: any };
  /** A result that is not in the conversation yet. It survives the server forgetting the task. */
  result?: { value: any };
}

/** Waits for the results of tool calls that a server finishes later. */
export class Tasks {
  /** Tasks that this process takes care of until their results are in the conversation. */
  readonly #following = new Set<string>();
  /** Tasks whose results went to a tool call that is not stored yet. */
  readonly #handedOver = new Map<string, string>();

  constructor(readonly rholet: Rholet) {
    rholet.events.on("tool.finished", ({ call_id }) => {
      const key = this.#handedOver.get(call_id);
      if (key) this.#forget(key);
      this.#handedOver.delete(call_id);
    });
    this.reportSaved();
  }

  #pending(): Record<string, Pending> {
    return this.rholet.state.get(STATE) ?? {};
  }

  #forget(key: string) {
    const { [key]: _, ...others } = this.#pending();
    this.rholet.state.set(STATE, others);
    this.#following.delete(key);
  }

  #cache(key: string, value: any) {
    const pending = this.#pending();
    const current = pending[key];
    if (!current) return;
    this.rholet.state.set(STATE, { ...pending, [key]: { ...current, result: { value } } });
  }

  /** Tells the model how a task of an earlier process ended. */
  #deliver(
    key: string,
    owner: string,
    taskId: string,
    tool: string,
    completed: Promise<any>,
    format: any = {},
  ) {
    const about = `[A tool call from before a restart ended: ${tool} of the MCP server ${owner}]`;
    completed
      .then((result) => (toOutput(this.rholet, format, result) as { content: Block[] }).content)
      .catch((error): Block[] => [{ type: "text", text: `It failed: ${error.message}` }])
      .then(async (content) => {
        const texts = content.map((block) => (block.type === "text" ? block.text : `[${block.type}]`));
        const images = content.flatMap((block) =>
          block.type === "image" ? [{ media_type: block.media_type, data: block.data }] : [],
        );
        await report(this.rholet, [about, ...texts].join("\n"), images);
        this.#forget(key);
      })
      .catch((error) => {
        this.#following.delete(key);
        this.rholet.log.warn(`[${owner}] task ${taskId}:`, error);
      });
  }

  /** Reports results that are already local, even when their server never connects again. */
  reportSaved() {
    for (const [key, { server: owner, taskId, tool, format, result: saved }] of Object.entries(this.#pending())) {
      if (!saved || this.#following.has(key)) continue;
      this.#following.add(key);
      this.#deliver(key, owner, taskId, tool, Promise.resolve(saved.value), format);
    }
  }

  /** Goes on with the tasks an earlier process of this session started, and tells the model how they end. */
  resume(server: Server, watch: Watch, find: (tool: string) => any = () => undefined) {
    for (const [key, { server: owner, taskId, tool, format, result: saved }] of Object.entries(this.#pending())) {
      if (owner !== server.name || this.#following.has(key)) continue;
      this.#following.add(key);
      const completed = saved
        ? Promise.resolve(saved.value)
        : this.#follow(server, watch, { taskId, status: "working", pollIntervalMs: 0 }, {});
      this.#deliver(key, owner, taskId, tool, completed, format ?? find(tool) ?? {});
    }
  }

  async follow(server: Server, watch: Watch, tool: any, created: any, options: RequestOptions): Promise<any> {
    const { taskId } = created;
    const key = JSON.stringify([server.name, taskId]);
    this.#following.add(key);
    const format = {
      ...(tool.outputSchema !== undefined && { outputSchema: tool.outputSchema }),
      ...(tool._meta !== undefined && { _meta: tool._meta }),
    };
    const pending = {
      server: server.name,
      taskId,
      tool: tool.name,
      ...(Object.keys(format).length > 0 && { format }),
    };
    this.rholet.state.set(STATE, { ...this.#pending(), [key]: pending });
    try {
      return await this.#follow(server, watch, created, options);
    } finally {
      if (options.callId && !options.signal?.aborted) this.#handedOver.set(options.callId, key);
      else this.#forget(key);
    }
  }

  async #follow(server: Server, watch: Watch, created: any, options: RequestOptions) {
    const { taskId } = created;
    watch.setTask(taskId, true);
    try {
      const result = await this.#wait(server, created, options);
      this.#cache(JSON.stringify([server.name, taskId]), result);
      return result;
    } catch (error) {
      if (options.signal?.aborted) {
        server.request("tasks/cancel", { taskId }).catch((e) => this.rholet.log.warn(`[${server.name}] task ${taskId}:`, e));
      }
      throw error;
    } finally {
      watch.setTask(taskId, false);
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
        const unfinished = failureOf(task);
        if (unfinished) throw unfinished;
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
