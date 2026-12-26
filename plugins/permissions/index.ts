import { type PermissionRequest, definePlugin } from "@rholet/sdk";

type Mode = "ask" | "auto" | "readonly";

interface Rule {
  tool: string;
  pattern?: string;
}

interface Remembered {
  tool: string;
  command?: string;
  path?: string;
  paths?: string[];
  within?: string;
}

const parseRule = (text: string): Rule => {
  const match = text.match(/^([^()]+)(?:\(([\s\S]*)\))?$/);
  if (!match) throw new Error(`invalid permission rule: ${text}`);
  return { tool: match[1].trim(), pattern: match[2] };
};

const glob = (pattern: string, text: string) =>
  new RegExp(`^${pattern.split("*").map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join("[\\s\\S]*")}$`).test(text);

const isWithin = (path: string, dir: string) => path === dir || path.startsWith(dir === "/" ? "/" : `${dir}/`);

const segments = (command: string) => command.split(/&&|\|\||[;|&\n]/).map((part) => part.trim()).filter(Boolean);

/** Constructs that can hide another command or write a file inside an allowed one. */
const isOpaque = (command: string) => /[`<>]|\$\(/.test(command);

export default definePlugin(async (rholet) => {
  const mode: Mode = rholet.config.mode ?? "ask";
  if (!["ask", "auto", "readonly"].includes(mode)) throw new Error(`unknown permission mode: ${mode}`);
  const allow: Rule[] = (rholet.config.allow ?? []).map(parseRule);
  const deny: Rule[] = (rholet.config.deny ?? []).map(parseRule);
  const cwd = await rholet.fs.resolve(rholet.session.cwd);

  const remembered = () => rholet.state.get<Remembered[]>("remembered") ?? [];
  const pathsOf = async ({ access }: PermissionRequest) => {
    const described = [access.path, ...(access.paths ?? [])].filter((path): path is string => path !== undefined);
    return Promise.all(described.map((path) => rholet.fs.resolve(path)));
  };

  const relative = (path: string) => (isWithin(path, cwd) ? path.slice(cwd.length + 1) : path);
  const matchesPath = (pattern: string, path: string) => glob(pattern, path) || glob(pattern, relative(path));

  const isDenied = ({ tool, access }: PermissionRequest, paths: string[]) =>
    deny
      .filter((rule) => glob(rule.tool, tool))
      .some(({ pattern }) => {
        if (pattern === undefined) return true;
        if (access.command !== undefined) {
          return [access.command, ...segments(access.command)].some((part) => glob(pattern, part));
        }
        return paths.some((path) => matchesPath(pattern, path));
      });

  const isAllowed = ({ tool, access }: PermissionRequest, paths: string[]) => {
    const rules = allow.filter((rule) => glob(rule.tool, tool));
    if (rules.some((rule) => rule.pattern === undefined)) return true;
    const matches = (test: (pattern: string) => boolean) => rules.some((rule) => test(rule.pattern!));
    if (access.command !== undefined) {
      const parts = segments(access.command);
      return parts.length > 0 && !isOpaque(access.command) && parts.every((part) => matches((p) => glob(p, part)));
    }
    return paths.length > 0 && paths.every((path) => matches((pattern) => matchesPath(pattern, path)));
  };

  const isRemembered = ({ tool, access }: PermissionRequest, paths: string[]) =>
    remembered().some((entry) => {
      if (entry.tool !== tool && !(entry.within && access.kind === "write")) return false;
      if (entry.command !== undefined) return entry.command === access.command;
      if (entry.paths !== undefined) {
        return entry.paths.length === paths.length && paths.every((path) => entry.paths!.includes(path));
      }
      if (entry.path !== undefined) return paths.length === 1 && entry.path === paths[0];
      if (entry.within !== undefined) return paths.length === 1 && isWithin(paths[0], entry.within);
      return true;
    });

  rholet.permissions.register({
    async decide(request) {
      const { kind } = request.access;
      const paths = await pathsOf(request);
      if (isDenied(request, paths)) return { action: "deny", reason: "a deny rule matches this call" };
      if (kind === "none") return { action: "allow" };
      if (kind === "read" && paths.length > 0 && paths.every((path) => isWithin(path, cwd))) return { action: "allow" };
      if (mode === "readonly" && kind !== "read") return { action: "deny", reason: "the session is read-only" };
      if (mode === "auto" || isAllowed(request, paths) || isRemembered(request, paths)) return { action: "allow" };
      return { action: "ask", reason: paths.some((path) => !isWithin(path, cwd)) ? "outside the working directory" : "" };
    },
    async resolved({ decision, ...request }) {
      if (decision !== "allow_always") return;
      const { tool, access } = request;
      const paths = await pathsOf(request);
      const entry: Remembered = { tool };
      if (access.command !== undefined) entry.command = access.command;
      else if (paths.length === 1 && access.kind === "write" && isWithin(paths[0], cwd)) entry.within = cwd;
      else if (paths.length > 1) entry.paths = paths;
      else if (paths.length === 1) entry.path = paths[0];
      rholet.state.set("remembered", [...remembered(), entry]);
    },
  });
});
