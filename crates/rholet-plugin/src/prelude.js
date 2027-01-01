(() => {
  const host = globalThis.__host;
  delete globalThis.__host;

  const handlers = new Map();
  const pending = new Map();
  const calls = new Map();
  let nextHandler = 1;
  let nextOp = 1;

  class AbortError extends Error {
    constructor(message = "aborted") {
      super(message);
      this.name = "AbortError";
    }
  }

  const encodeError = (e) => {
    if (e === null || typeof e !== "object") return JSON.stringify({ message: String(e) });
    return JSON.stringify({
      name: e.name ?? "Error",
      message: String(e.message ?? e),
      retryable: e.retryable === true,
    });
  };
  const decodeError = ({ name, message, retryable }) =>
    name === "AbortError" ? new AbortError(message) : Object.assign(new Error(message), { name, retryable });

  class AbortSignal {
    #listeners = new Set();
    aborted = false;
    reason = undefined;
    addEventListener(type, listener) {
      if (type === "abort") this.#listeners.add(listener);
    }
    removeEventListener(_type, listener) {
      this.#listeners.delete(listener);
    }
    throwIfAborted() {
      if (this.aborted) throw this.reason;
    }
    static _abort(signal, reason) {
      if (signal.aborted) return;
      signal.aborted = true;
      signal.reason = reason ?? new AbortError();
      const listeners = [...signal.#listeners];
      signal.#listeners.clear();
      for (const listener of listeners) {
        try {
          listener({ type: "abort", target: signal });
        } catch (e) {
          log("error", [e]);
        }
      }
    }
  }
  const abortSignal = AbortSignal._abort;
  delete AbortSignal._abort;
  class AbortController {
    signal = new AbortSignal();
    abort(reason) {
      abortSignal(this.signal, reason);
    }
  }

  const op = (name, args = {}, signal) =>
    new Promise((resolve, reject) => {
      if (signal?.aborted) return reject(signal.reason);
      const id = nextOp++;
      const onAbort = () => {
        pending.delete(id);
        host.cancel(id);
        reject(signal.reason);
      };
      signal?.addEventListener("abort", onAbort);
      const finish = (settle) => (value) => {
        signal?.removeEventListener("abort", onAbort);
        settle(value);
      };
      pending.set(id, { resolve: finish(resolve), reject: finish(reject) });
      host.op(id, name, JSON.stringify(args));
    });

  const opSync = (name, args = {}) => {
    const { ok, error } = JSON.parse(host.opSync(name, JSON.stringify(args)));
    if (error) throw decodeError(error);
    return ok;
  };

  const show = (v) => {
    if (typeof v === "string") return v;
    if (v instanceof Error) return `${v.name}: ${v.message}\n${v.stack ?? ""}`.trimEnd();
    return JSON.stringify(v) ?? String(v);
  };
  const log = (level, args) => opSync("log", { level, text: args.map(show).join(" ") });
  const console = Object.fromEntries(
    ["debug", "info", "warn", "error"].map((level) => [level, (...args) => log(level, args)]),
  );
  console.log = console.info;

  const timers = new Map();
  let nextTimer = 1;
  const clearTimer = (id) => {
    timers.get(id)?.abort();
    timers.delete(id);
  };
  const startTimer = (callback, ms, args, repeat) => {
    const id = nextTimer++;
    const controller = new AbortController();
    timers.set(id, controller);
    (async () => {
      do {
        await op("timer.sleep", { ms: Math.max(0, Number(ms) || 0) }, controller.signal);
        if (!repeat) timers.delete(id);
        await callback(...args);
      } while (repeat && !controller.signal.aborted);
    })().catch((e) => {
      if (e?.name !== "AbortError") log("error", [e]);
    });
    return id;
  };

  Object.assign(globalThis, {
    AbortController,
    AbortSignal,
    console,
    setTimeout: (callback, ms, ...args) => startTimer(callback, ms, args, false),
    setInterval: (callback, ms, ...args) => startTimer(callback, Math.max(1, Number(ms) || 0), args, true),
    clearTimeout: clearTimer,
    clearInterval: clearTimer,
  });

  const sleep = (ms, { signal } = {}) => op("timer.sleep", { ms }, signal);

  const handle = (fn) => {
    if (typeof fn !== "function") throw new TypeError("expected a function");
    const id = nextHandler++;
    handlers.set(id, fn);
    return id;
  };

  const register = (kind, name, spec, functions) => {
    const ids = Object.fromEntries(Object.entries(functions).filter(([, fn]) => fn).map(([k, fn]) => [k, handle(fn)]));
    const id = opSync("register", { kind, name, spec, handlers: ids });
    return {
      dispose() {
        opSync("unregister", { id });
        for (const handler of Object.values(ids)) handlers.delete(handler);
      },
    };
  };

  async function* lines(chunks) {
    let rest = "";
    for await (const chunk of chunks) {
      const parts = (rest + chunk).split("\n");
      rest = parts.pop();
      for (const line of parts) yield line.endsWith("\r") ? line.slice(0, -1) : line;
    }
    if (rest) yield rest;
  }

  class Response {
    #rid;
    #signal;
    constructor({ status, headers, rid }, signal) {
      this.status = status;
      this.ok = status >= 200 && status < 300;
      this.headers = headers;
      this.#rid = rid;
      this.#signal = signal;
    }
    async *chunks() {
      try {
        for (;;) {
          const chunk = await op("http.read", { rid: this.#rid }, this.#signal);
          if (chunk === null) return;
          yield chunk;
        }
      } finally {
        opSync("resource.close", { rid: this.#rid });
      }
    }
    lines() {
      return lines(this.chunks());
    }
    async *events() {
      let event = "message";
      let data = [];
      for await (const line of this.lines()) {
        if (line === "") {
          if (data.length) yield { event, data: data.join("\n") };
          event = "message";
          data = [];
          continue;
        }
        const colon = line.indexOf(":");
        const field = colon < 0 ? line : line.slice(0, colon);
        const value = colon < 0 ? "" : line.slice(colon + 1).replace(/^ /, "");
        if (field === "event") event = value;
        else if (field === "data") data.push(value);
      }
      if (data.length) yield { event, data: data.join("\n") };
    }
    async text() {
      let text = "";
      for await (const chunk of this.chunks()) text += chunk;
      return text;
    }
    async json() {
      return JSON.parse(await this.text());
    }
  }

  const http = {
    async fetch(url, { method = "GET", headers = {}, body, timeoutMs, signal } = {}) {
      return new Response(
        await op("http.request", { url: String(url), method, headers, body, timeout_ms: timeoutMs }, signal),
        signal,
      );
    },
  };

  class Process {
    #rid;
    constructor({ rid, pid }) {
      this.#rid = rid;
      this.pid = pid;
    }
    read({ signal } = {}) {
      return op("process.read", { rid: this.#rid }, signal);
    }
    write(text) {
      return op("process.write", { rid: this.#rid, text });
    }
    closeStdin() {
      return op("process.close_stdin", { rid: this.#rid });
    }
    kill() {
      return op("process.kill", { rid: this.#rid });
    }
    dispose() {
      opSync("resource.close", { rid: this.#rid });
    }
  }

  const spawnArgs = ({ command, args, shell, cwd, env, stdin }) => ({ command, args, shell, cwd, env, stdin });
  const process = {
    async spawn(options) {
      return new Process(await op("process.spawn", { ...spawnArgs(options), stdin: true }));
    },
    async run({ input, timeoutMs, maxOutput = 1024 * 1024, onOutput, signal, ...options }) {
      signal?.throwIfAborted();
      const child = new Process(await op("process.spawn", { ...spawnArgs(options), stdin: input !== undefined }));
      const result = { code: null, signal: null, stdout: "", stderr: "", truncated: false, timedOut: false };
      const stop = () => void child.kill().catch(() => {});
      const timer =
        timeoutMs === undefined
          ? undefined
          : setTimeout(() => {
              result.timedOut = true;
              stop();
            }, timeoutMs);
      if (signal?.aborted) stop();
      signal?.addEventListener("abort", stop);
      try {
        if (input !== undefined) {
          child.write(input).then(() => child.closeStdin()).catch(() => {});
        }
        for (;;) {
          const chunk = await child.read();
          if (chunk.exit) {
            Object.assign(result, chunk.exit);
            break;
          }
          onOutput?.(chunk);
          const joined = result[chunk.stream] + chunk.text;
          if (joined.length > maxOutput) result.truncated = true;
          const kept = maxOutput > 0 ? joined.slice(-maxOutput) : "";
          const startsInsideCharacter = kept.length < joined.length && /^[\udc00-\udfff]/.test(kept);
          result[chunk.stream] = startsInsideCharacter ? kept.slice(1) : kept;
        }
      } finally {
        clearTimeout(timer);
        signal?.removeEventListener("abort", stop);
        child.dispose();
      }
      signal?.throwIfAborted();
      return result;
    },
  };

  const fs = {
    readText: (path) => op("fs.read_text", { path }),
    readBase64: (path) => op("fs.read_base64", { path }),
    writeText: (path, text) => op("fs.write_text", { path, text }),
    stat: (path) => op("fs.stat", { path }),
    list: (path) => op("fs.list", { path }),
    mkdir: (path) => op("fs.mkdir", { path }),
    remove: (path) => op("fs.remove", { path }),
    resolve: (path) => op("fs.resolve", { path }),
    glob: (pattern, { path = ".", limit = 1000, signal } = {}) => op("fs.glob", { pattern, path, limit }, signal),
    grep: (pattern, { path = ".", glob, ignoreCase = false, limit = 1000, signal } = {}) =>
      op("fs.grep", { pattern, path, glob, ignore_case: ignoreCase, limit }, signal),
  };

  class SessionConnection {
    #rid;
    constructor(rid) {
      this.#rid = rid;
    }
    call(method, params = {}, { signal } = {}) {
      return op("sessions.call", { rid: this.#rid, method, params }, signal);
    }
    async *events({ signal } = {}) {
      for (;;) {
        const event = await op("sessions.next_event", { rid: this.#rid }, signal);
        if (event === null) return;
        yield event;
      }
    }
    close() {
      opSync("sessions.close", { rid: this.#rid });
    }
  }

  const sessions = {
    list: () => op("sessions.list"),
    create: (params = {}) => op("sessions.create", params),
    stop: (id) => op("sessions.stop", { session_id: id }),
    delete: (id) => op("sessions.delete", { session_id: id }),
    connect: async (id) => new SessionConnection(await op("sessions.connect", { session_id: id })),
  };


  class McpConnection {
    #rid;
    constructor({ rid, server }) {
      this.#rid = rid;
      this.server = Object.freeze(server);
    }
    request(method, params = {}, { signal, key, timeoutMs, fresh, headers } = {}) {
      const options = { key, timeout_ms: timeoutMs, fresh, headers };
      return op("mcp.request", { rid: this.#rid, method, params, ...options }, signal);
    }
    async *events({ signal } = {}) {
      for (;;) {
        const event = await op("mcp.next_event", { rid: this.#rid }, signal);
        if (event === null) return;
        yield event;
      }
    }
    respond(id, result) {
      return op("mcp.respond", { rid: this.#rid, id, result });
    }
    close() {
      return op("mcp.close", { rid: this.#rid });
    }
  }

  class McpSignIn {
    #rid;
    constructor({ rid, url }) {
      this.#rid = rid;
      this.url = url;
    }
    finished({ signal } = {}) {
      return op("mcp.sign_in_finished", { rid: this.#rid }, signal);
    }
    paste(address) {
      return op("mcp.sign_in_paste", { rid: this.#rid, address });
    }
    close() {
      return op("mcp.close", { rid: this.#rid });
    }
  }

  class McpApps {
    #rid;
    constructor({ rid, url }) {
      this.#rid = rid;
      this.url = url;
    }
    sandbox(csp) {
      return op("mcp.apps_sandbox", { rid: this.#rid, csp });
    }
    closeSandbox(url) {
      return op("mcp.apps_close_sandbox", { rid: this.#rid, url });
    }
    send(message) {
      return op("mcp.apps_send", { rid: this.#rid, message });
    }
    async *events({ signal } = {}) {
      for (;;) {
        const event = await op("mcp.apps_next_event", { rid: this.#rid }, signal);
        if (event === null) return;
        yield event;
      }
    }
    close() {
      return op("mcp.close", { rid: this.#rid });
    }
  }

  const mcp = {
    connect: async (request, { signal } = {}) => {
      const opened = await op("mcp.connect", request, signal);
      return "rid" in opened ? new McpConnection(opened) : opened;
    },
    signIn: async (request, { signal } = {}) => new McpSignIn(await op("mcp.sign_in", request, signal)),
    signOut: (server) => op("mcp.sign_out", { server }),
    openApps: async () => new McpApps(await op("mcp.apps_open")),
    verifySkillFile: (skill, contents) => opSync("mcp.verify_skill_file", { skill, contents }) ?? undefined,
  };

  const exec = {
    start: (options) => op("exec.start", options),
    wait: (execId, { timeoutMs, offset, signal } = {}) =>
      op("exec.wait", { exec_id: execId, timeout_ms: timeoutMs, offset }, signal),
    read: (execId, { offset, maxOutput, signal } = {}) =>
      op("exec.read", { exec_id: execId, offset, max_output: maxOutput }, signal),
    stop: (execId) => op("exec.stop", { exec_id: execId }),
    list: () => op("exec.list"),
  };

  const createApi = (info) => {
    const session = Object.freeze({
      ...info.session,
      get model() {
        return opSync("session.meta").model ?? undefined;
      },
      get effort() {
        return opSync("session.meta").effort ?? undefined;
      },
      get title() {
        return opSync("session.meta").title ?? undefined;
      },
    });
    const model = {
      complete: (request, { signal, turn_id } = {}) =>
        op("model.complete", turn_id ? { ...request, turn_id } : request, signal),
      list: () => op("model.list"),
    };
    const toolContext = (meta, signal) => ({
      callId: meta.call_id,
      signal,
      output: (text) => opSync("tool.output", { call_id: meta.call_id, text: String(text) }),
    });
    return {
      plugin: Object.freeze(info.plugin),
      config: info.config,
      paths: Object.freeze(info.paths),
      env: (name) => opSync("env", { name }) ?? undefined,
      session,
      model,
      fs,
      process,
      exec,
      http,
      sessions,
      mcp,
      schema: { validate: (schema, value, what = "value") => opSync("schema.validate", { schema, value, what }) ?? undefined },
      accounts: {
        get: (name, { signal } = {}) => op("accounts.get", { name }, signal),
      },
      sleep,
      log: console,
      messages: () => opSync("messages"),
      updateSession: (patch) => opSync("session.update", patch),
      state: {
        get: (key) => opSync("state.get", { key }) ?? undefined,
        set: (key, value) => opSync("state.set", { key, value: value ?? null }),
        delete: (key) => opSync("state.set", { key, value: null }),
      },
      tools: {
        register: ({ name, description, parameters, parallel = false, run, permission }) =>
          register("tool", name, { description, parameters, parallel }, {
            run: ({ input, ...meta }, signal) => run(input, toolContext(meta, signal)),
            permission,
          }),
        list: () => opSync("tools.list"),
      },
      codemode: {
        run: (request, { signal } = {}) => op("codemode.run", request, signal),
      },
      providers: {
        register: ({ id, auth, api, stream, models }) =>
          register("provider", id, { auth: auth ?? null, api: api ?? null }, {
            stream: async ({ stream_id, request }, signal) => {
              for await (const event of stream(request, { signal })) {
                signal.throwIfAborted();
                opSync("stream.event", { stream_id, event });
              }
            },
            models: models && ((_, signal) => models({ signal })),
          }),
      },
      loop: {
        register: ({ run }) =>
          register("loop", "loop", {}, {
            run: ({ turn_id }, signal) =>
              run({
                id: turn_id,
                signal,
                messages: () => opSync("messages"),
                openCalls: () => opSync("turn.open_calls", { turn_id }),
                context: () => op("turn.context", { turn_id }),
                takeQueued: () => op("turn.take_queued", { turn_id }),
                generate: (request) => op("turn.generate", { turn_id, request }),
                runTool: (call) => op("turn.run_tool", { turn_id, call }),
              }),
          }),
      },
      context: {
        register: ({ build }) =>
          register("context", "context", {}, { build: (request, signal) => build(request, { signal }) }),
      },
      permissions: {
        register: ({ decide, resolved }) =>
          register("permissions", "permissions", {}, {
            decide: (request, signal) => decide(request, { signal }),
            resolved: resolved && ((request) => resolved(request)),
          }),
      },
      commands: {
        register: ({ name, description = "", run }) =>
          register("command", name, { description }, { run: ({ args }, signal) => run(args, { signal }) }),
        list: () => opSync("commands.list"),
      },
      rpc: {
        expose: (method, fn) => register("rpc", method, {}, { run: (params, signal) => fn(params, { signal }) }),
      },
      hooks: {
        on: (name, fn) => register("hook", name, {}, { run: (payload, signal) => fn(payload, { signal }) }),
      },
      events: {
        on: (type, fn) => register("event", type, {}, { run: (event) => fn(event) }),
        emit: (name, payload = null) => opSync("events.emit", { name, payload }),
      },
      approvals: {
        request: (request, { signal } = {}) => op("approvals.request", request, signal),
      },
      elicitations: {
        request: (request, { signal } = {}) => op("elicitations.request", request, signal),
      },
      ui: {
        notify: (text, level = "info") => opSync("notify", { text, level }),
      },
    };
  };

  const complete = (id, promise) =>
    promise.then(
      (value) => host.complete(id, true, JSON.stringify(value ?? null)),
      (error) => host.complete(id, false, encodeError(error)),
    );

  globalThis.__bridge = Object.freeze({
    start(evaluated, namespace, info) {
      complete(
        0,
        (async () => {
          await evaluated;
          if (typeof namespace.default !== "function") {
            throw new TypeError("a plugin must export a function as its default export");
          }
          await namespace.default(createApi(JSON.parse(info)));
        })(),
      );
    },
    invoke(id, handler, args) {
      const controller = new AbortController();
      calls.set(id, controller);
      complete(
        id,
        (async () => {
          const fn = handlers.get(handler);
          if (!fn) throw new Error("the handler was disposed");
          return await fn(JSON.parse(args), controller.signal);
        })().finally(() => calls.delete(id)),
      );
    },
    abort(id) {
      calls.get(id)?.abort();
    },
    settle(id, ok, body) {
      const entry = pending.get(id);
      pending.delete(id);
      if (!entry) return;
      if (ok) entry.resolve(JSON.parse(body));
      else entry.reject(decodeError(JSON.parse(body)));
    },
  });
})();
