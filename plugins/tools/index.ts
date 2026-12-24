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

export default definePlugin((rholet) => {
  const { fs } = rholet;
  const { shell_timeout_seconds = 120 } = rholet.config;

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
    name: "bash",
    description:
      "Run a shell command in the working directory. Each call starts a new shell. Long output keeps its end. " +
      "Processes left in the background are killed when the command returns.",
    parameters: object(
      {
        command: string("Command line for sh -c"),
        timeout_seconds: integer(`Limit, ${shell_timeout_seconds} by default`),
      },
      ["command"],
    ),
    permission: ({ command }) => ({ kind: "execute", command, title: `$ ${command.split("\n")[0]}`, detail: command }),
    async run({ command, timeout_seconds = shell_timeout_seconds }, { signal, output }) {
      let tail = "";
      let total = 0;
      const result = await rholet.process.run({
        shell: command,
        timeoutMs: timeout_seconds * 1000,
        maxOutput: 0,
        signal,
        onOutput({ text }) {
          tail = (tail + text).slice(-MAX_OUTPUT);
          total += text.length;
          output(text);
        },
      });
      const text = total > tail.length ? `(${total - tail.length} characters cut)\n${tail}` : tail;
      const status = result.timedOut
        ? `timed out after ${timeout_seconds}s`
        : result.code === null
          ? `killed by signal ${result.signal}`
          : `exit code ${result.code}`;
      if (result.code === 0 && !result.timedOut) return text || "(no output)";
      return { content: `${text}${text && !text.endsWith("\n") ? "\n" : ""}(${status})`, is_error: true };
    },
  });
});
