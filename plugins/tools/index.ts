import { definePlugin } from "@rholet/sdk";

const MAX_LINES = 2000;
const MAX_LINE_LENGTH = 2000;
const MAX_OUTPUT = 30_000;
const IMAGES: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
};

const object = (properties: object, required: string[]) => ({
  type: "object",
  properties,
  required,
  additionalProperties: false,
});
const string = (description: string) => ({ type: "string", description });
const integer = (description: string) => ({ type: "integer", minimum: 1, description });

const prefixed = (sign: string, text: string) =>
  text
    .split("\n")
    .map((line) => `${sign}${line}`)
    .join("\n");

/** Where the free-text answer to a select or multiselect question goes. */
interface Companion {
  key: string;
  type: "select" | "multiselect";
}

const choiceSchema = (key: string, type: Companion["type"], question: any, base: object) => {
  const options = question.options;
  if (!Array.isArray(options) || options.length < 2 || options.length > 4) {
    throw new Error(`${key}: ${type} needs 2-4 options`);
  }
  if (new Set(options).size !== options.length) throw new Error(`${key}: options must be distinct`);
  if (type === "select") return { ...base, type: "string", enum: options };
  return {
    ...base,
    type: "array",
    items: { type: "string", enum: options },
    ...(question.required === true ? { minItems: 1 } : {}),
  };
};

const questionSchema = (key: string, type: string, question: any) => {
  const base = {
    title: String(question.question),
    ...(question.description ? { description: String(question.description) } : {}),
  };
  switch (type) {
    case "select":
    case "multiselect":
      return choiceSchema(key, type, question, base);
    case "text":
      return { ...base, type: "string", ...(question.required === true ? { minLength: 1 } : {}) };
    case "number":
    case "integer":
    case "boolean":
      return { ...base, type };
    default:
      throw new Error(`${key}: unsupported type ${type}`);
  }
};

const companionSchema = (type: Companion["type"], question: any) => ({
  type: "string",
  title: `Other answer for: ${question.question}`,
  description:
    type === "select"
      ? "Optional free-text answer. A non-empty answer replaces the selected option."
      : "Optional free-text answer. A non-empty answer is added to the selected options.",
});

const answerSchema = (questions: any[]) => {
  const properties: Record<string, any> = {};
  const required: string[] = [];
  const companions = new Map<string, Companion>();
  const keys = new Set<string>();
  for (const [index, question] of questions.entries()) {
    const key = String(question.key ?? "");
    if (!/^[a-z][a-z0-9_]*$/.test(key)) throw new Error(`question ${index + 1}: key must be snake_case`);
    if (keys.has(key)) throw new Error(`question key ${key} is repeated or collides with a companion key`);
    keys.add(key);
    const type = question.type ?? (question.options ? "select" : "text");
    properties[key] = questionSchema(key, type, question);
    if ((type === "select" || type === "multiselect") && question.allow_custom !== false) {
      const customKey = `${key}_custom`;
      if (keys.has(customKey)) throw new Error(`${key}: companion key ${customKey} collides with a question key`);
      keys.add(customKey);
      companions.set(key, { key: customKey, type });
      properties[customKey] = companionSchema(type, question);
      if (question.required === true) properties[key]._meta = { "rholet:required-alternative": customKey };
    } else if (question.required === true) {
      required.push(key);
    }
  }
  return { properties, required, companions };
};

const mergeCustomAnswers = (answers: Record<string, any>, companions: Map<string, Companion>) => {
  const content = { ...answers };
  for (const [key, companion] of companions) {
    const custom = content[companion.key];
    delete content[companion.key];
    if (typeof custom !== "string" || custom.trim() === "") continue;
    if (companion.type === "multiselect") {
      content[key] = [...(Array.isArray(content[key]) ? content[key] : []), custom];
    } else {
      content[key] = custom;
    }
  }
  return content;
};

export default definePlugin((rholet) => {
  const { fs } = rholet;
  const { shell_timeout_seconds = 120 } = rholet.config;

  const liveRead = async (execId: string, offset: number, output: (text: string) => void) => {
    const chunk = await rholet.exec.read(execId, { offset, maxOutput: 16 * 1024 });
    if (chunk.text) output(chunk.text);
    return chunk.next_offset;
  };

  const watchExec = async (
    execId: string,
    timeoutMs: number,
    output: (text: string) => void,
    signal: AbortSignal,
  ) => {
    let offset = 0;
    const deadline = Date.now() + timeoutMs;
    try {
      for (;;) {
        const remaining = deadline - Date.now();
        const waited = await rholet.exec.wait(execId, {
          timeoutMs: Math.max(0, remaining),
          offset: remaining > 0 ? offset : undefined,
          signal,
        });
        offset = await liveRead(execId, offset, output);
        if (waited.reason !== "output") return waited;
      }
    } catch (error: any) {
      if (!signal.aborted) throw error;
      await rholet.exec.stop(execId);
      const stopped = await rholet.exec.wait(execId, { timeoutMs: 3000 });
      offset = await liveRead(execId, offset, output);
      return { ...stopped, reason: "cancelled" as const };
    }
  };

  const outputSnapshot = async (execId: string) =>
    (await rholet.exec.read(execId, { maxOutput: MAX_OUTPUT })).text;

  const finishText = (text: string, status: string) =>
    `${text}${text && !text.endsWith("\n") ? "\n" : ""}(${status})`;

  const runningResult = async (exec: any, reason: string) => {
    const text = await outputSnapshot(exec.id);
    const action = reason === "prompt" ? "a user message is pending" : `the wait reached its limit`;
    return finishText(
      text,
      `${action}; still running as exec ${exec.id}; full output: ${exec.log_path}; ` +
        `use exec {"action":"wait","exec_id":"${exec.id}"} to wait or {"action":"stop","exec_id":"${exec.id}"} to stop it`,
    );
  };

  const finishedResult = async (exec: any) => {
    const text = await outputSnapshot(exec.id);
    if (exec.log_error) {
      return { content: finishText(text, exec.log_error), is_error: true };
    }
    const status =
      exec.status === "stopped"
        ? "stopped"
        : exec.status === "interrupted"
          ? "interrupted; the session stopped before the process end was observed"
          : exec.exit_code === null || exec.exit_code === undefined
            ? `killed by signal ${exec.exit_signal}`
            : `exit code ${exec.exit_code}`;
    if (exec.status === "exited" && exec.exit_code === 0) {
      return finishText(text || "(no output)", status);
    }
    return { content: finishText(text, status), is_error: true };
  };

  rholet.tools.register({
    name: "read",
    description:
      "Read a file. Text comes back with line numbers. PNG, JPEG, GIF and WebP files come back as images. " +
      `Reads up to ${MAX_LINES} lines; use offset and limit for longer files.`,
    parameters: object(
      {
        path: string("File to read"),
        offset: integer("First line, starting at 1"),
        limit: integer("Number of lines"),
      },
      ["path"],
    ),
    parallel: true,
    permission: ({ path }) => ({ kind: "read", path, title: `read ${path}` }),
    async run({ path, offset = 1, limit = MAX_LINES }) {
      const media_type = IMAGES[path.split(".").at(-1)!.toLowerCase()];
      if (media_type) return { content: [{ type: "image", media_type, data: await fs.readBase64(path) }] };
      const text = await fs.readText(path);
      if (text === "") return "(empty file)";
      const lines = text.replace(/\n$/, "").split("\n");
      const shown = lines.slice(offset - 1, offset - 1 + limit);
      if (shown.length === 0) throw new Error(`${path} has only ${lines.length} lines`);
      const body = shown.map((line, i) => `${offset + i}\t${line.slice(0, MAX_LINE_LENGTH)}`).join("\n");
      const end = offset - 1 + shown.length;
      return end < lines.length ? `${body}\n(${lines.length - end} more lines; continue with offset ${end + 1})` : body;
    },
  });

  rholet.tools.register({
    name: "write",
    description: "Create a file or replace its whole content. Use edit to change part of an existing file.",
    parameters: object({ path: string("File to write"), content: { type: "string" } }, ["path", "content"]),
    permission: ({ path, content }) => ({
      kind: "write",
      path,
      title: `write ${path}`,
      detail: prefixed("+", content),
    }),
    async run({ path, content }) {
      await fs.writeText(path, content);
      return `wrote ${path}`;
    },
  });

  rholet.tools.register({
    name: "edit",
    description:
      "Replace text in a file. old_text must match the file exactly, including whitespace, and must occur once " +
      "unless replace_all is set.",
    parameters: object(
      {
        path: string("File to edit"),
        old_text: { type: "string", minLength: 1 },
        new_text: { type: "string" },
        replace_all: { type: "boolean" },
      },
      ["path", "old_text", "new_text"],
    ),
    permission: ({ path, old_text, new_text }) => ({
      kind: "write",
      path,
      title: `edit ${path}`,
      detail: `${prefixed("-", old_text)}\n${prefixed("+", new_text)}`,
    }),
    async run({ path, old_text, new_text, replace_all = false }) {
      const parts = (await fs.readText(path)).split(old_text);
      const count = parts.length - 1;
      if (count === 0) throw new Error(`old_text does not occur in ${path}`);
      if (count > 1 && !replace_all) {
        throw new Error(`old_text occurs ${count} times in ${path}; add surrounding lines or set replace_all`);
      }
      await fs.writeText(path, parts.join(new_text));
      return `replaced ${count} occurrence${count === 1 ? "" : "s"} in ${path}`;
    },
  });

  rholet.tools.register({
    name: "ls",
    description: "List a directory. Directories end with a slash.",
    parameters: object({ path: string("Directory, the working directory by default") }, []),
    parallel: true,
    permission: ({ path = "." }) => ({ kind: "read", path, title: `ls ${path}` }),
    async run({ path = "." }) {
      const entries = await fs.list(path);
      return entries.map((e) => (e.type === "directory" ? `${e.name}/` : e.name)).join("\n") || "(empty directory)";
    },
  });

  rholet.tools.register({
    name: "glob",
    description: "Find files by name, such as *.ts or src/**/*.rs. Files ignored by git are left out.",
    parameters: object(
      { pattern: string("Glob pattern"), path: string("Directory to search, the working directory by default") },
      ["pattern"],
    ),
    parallel: true,
    permission: ({ pattern, path = "." }) => ({ kind: "read", path, title: `glob ${pattern} in ${path}` }),
    async run({ pattern, path }, { signal }) {
      const { paths, truncated } = await fs.glob(pattern, { path, signal });
      if (paths.length === 0) return "no files match";
      return paths.join("\n") + (truncated ? "\n(more files match; narrow the pattern)" : "");
    },
  });

  rholet.tools.register({
    name: "grep",
    description: "Search file contents with a regular expression. Files ignored by git are left out.",
    parameters: object(
      {
        pattern: string("Regular expression in Rust regex syntax"),
        path: string("File or directory to search, the working directory by default"),
        glob: string("Only search files that match this pattern"),
        ignore_case: { type: "boolean" },
      },
      ["pattern"],
    ),
    parallel: true,
    permission: ({ pattern, path = "." }) => ({ kind: "read", path, title: `grep ${pattern} in ${path}` }),
    async run({ pattern, path, glob, ignore_case }, { signal }) {
      const { matches, truncated } = await fs.grep(pattern, { path, glob, ignoreCase: ignore_case, limit: 200, signal });
      if (matches.length === 0) return "no matches";
      const lines = matches.map((match) => `${match.path}:${match.line}: ${match.text}`);
      return lines.join("\n") + (truncated ? "\n(more matches; narrow the search)" : "");
    },
  });

  rholet.tools.register({
    name: "ask_user",
    description:
      "Ask the user structured questions and wait for the answers. Use it only when blocked on a decision that " +
      "the request, the code, or a sensible default cannot settle. Give select and multiselect questions 2-4 " +
      "distinct options with the recommended one first. Questions may be left unanswered unless required is true. " +
      "Never ask for passwords, tokens, keys, or other credentials.",
    parameters: object(
      {
        message: string("Short explanation of why input is needed"),
        questions: {
          type: "array",
          minItems: 1,
          maxItems: 4,
          items: object(
            {
              key: string("Stable snake_case answer key"),
              question: string("Question shown to the user"),
              type: {
                type: "string",
                enum: ["text", "select", "multiselect", "number", "integer", "boolean"],
              },
              options: {
                type: "array",
                minItems: 2,
                maxItems: 4,
                items: { type: "string", minLength: 1 },
              },
              required: { type: "boolean" },
              allow_custom: { type: "boolean" },
              description: string("Additional guidance shown under the question"),
            },
            ["key", "question"],
          ),
        },
      },
      ["message", "questions"],
    ),
    permission: () => ({ kind: "none", title: "ask the user a question" }),
    async run({ message, questions }, { callId, signal }) {
      const { properties, required, companions } = answerSchema(questions);
      const result = await rholet.elicitations.request(
        {
          message: String(message),
          call_id: callId,
          requested_schema: {
            type: "object",
            title: "Input needed",
            properties,
            ...(required.length ? { required } : {}),
          },
        },
        { signal },
      );
      if (result.action !== "accept") return JSON.stringify({ action: result.action });
      const content = mergeCustomAnswers(result.content ?? {}, companions);
      return JSON.stringify({ action: "accept", content });
    },
  });

  rholet.tools.register({
    name: "bash",
    description:
      "Run a shell command in the working directory. Each call starts a new session-owned execution. " +
      "If the command is still running when the wait ends or the user sends a message, this returns its exec id " +
      "and the process keeps running; use the exec tool to wait for it or stop it. Full output is always in its log file.",
    parameters: object(
      {
        command: string("Command line for sh -c"),
        timeout_seconds: integer(`Limit, ${shell_timeout_seconds} by default`),
      },
      ["command"],
    ),
    permission: ({ command }) => ({
      kind: "execute",
      command,
      title: `$ ${command.split("\n")[0]}`,
      detail: command,
      confined: false,
    }),
    async run({ command, timeout_seconds = shell_timeout_seconds }, { signal, output }) {
      const started = await rholet.exec.start({ shell: command });
      const waited = await watchExec(started.id, timeout_seconds * 1000, output, signal);
      if (waited.reason === "cancelled") {
        const text = await outputSnapshot(started.id);
        return { content: finishText(text, "cancelled by the user; the execution was stopped"), is_error: true };
      }
      if (waited.reason === "timeout" || waited.reason === "prompt") {
        return runningResult(waited.exec, waited.reason);
      }
      return finishedResult(waited.exec);
    },
  });

  rholet.tools.register({
    name: "exec",
    description:
      "Wait for or stop a session-owned execution started by bash. Waiting returns when the process exits, " +
      "output arrives, the timeout expires, or the user sends a message. Stopping terminates its process group.",
    parameters: object(
      {
        action: { type: "string", enum: ["wait", "stop"], description: "Whether to wait for or stop the execution" },
        exec_id: string("Execution id returned by bash"),
        timeout_seconds: integer("Wait limit, 30 by default"),
      },
      ["action", "exec_id"],
    ),
    permission: ({ action, exec_id }) =>
      action === "stop"
        ? {
            kind: "execute",
            command: `stop exec ${exec_id}`,
            title: `stop exec ${exec_id}`,
            detail: `Stop the process group of ${exec_id}`,
            confined: false,
          }
        : { kind: "none", title: `watch exec ${exec_id}` },
    async run({ action, exec_id, timeout_seconds = 30 }, { signal, output }) {
      if (action === "stop") {
        await rholet.exec.stop(exec_id);
        const waited = await rholet.exec.wait(exec_id, { timeoutMs: 3000 });
        if (waited.exec.status === "running") return runningResult(waited.exec, "timeout");
        return finishedResult(waited.exec);
      }
      const waited = await watchExec(exec_id, timeout_seconds * 1000, output, signal);
      if (waited.reason === "cancelled") {
        const text = await outputSnapshot(exec_id);
        return { content: finishText(text, "cancelled by the user; the execution was stopped"), is_error: true };
      }
      if (waited.reason === "timeout" || waited.reason === "prompt") {
        return runningResult(waited.exec, waited.reason);
      }
      return finishedResult(waited.exec);
    },
  });
});
