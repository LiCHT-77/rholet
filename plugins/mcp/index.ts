import { type McpServer, type Rholet, definePlugin } from "@rholet/sdk";
import { APPS, APP_SETTINGS, Apps } from "./apps";
import { EVENTS, Events, registerEventTools } from "./events";
import { Guard } from "./inbox";
import { Prompts } from "./prompts";
import { Watch, registerResourceTools } from "./resources";
import { type RequestOptions, Server, SignInRequired } from "./server";
import { SKILLS, Skills, registerSkillTools } from "./skills";
import { TASKS, Tasks } from "./tasks";
import { ToolNames, Tools, safeNames } from "./tools";

const MAX_INSTRUCTIONS = 4000;

const USAGE = `/mcp                      show the servers
/mcp login <server>       sign in, in the browser
/mcp login <server> <url> finish a sign-in with the address the browser ended up at
/mcp logout <server>      forget the sign-in
/mcp reconnect <server>   connect again
/mcp apps                 open the page that shows apps
/mcp unsubscribe <id>     end a subscription to an event
/mcp skill <server>       list the skills of a server
/mcp skill <server> <uri> read a skill before the model may load it`;

/** Values of the form `{ "env": "NAME" }` keep secrets out of the configuration file. */
const withSecrets = (rholet: Rholet, value: any): any => {
  if (value === null || typeof value !== "object") return value;
  if (Array.isArray(value)) return value.map((item) => withSecrets(rholet, item));
  if (typeof value.env === "string" && Object.keys(value).length === 1) {
    const secret = rholet.env(value.env);
    if (secret === undefined) throw new Error(`the environment variable ${value.env} is not set`);
    return secret;
  }
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, withSecrets(rholet, item)]));
};

const readConfig = (rholet: Rholet, config: any): McpServer => ({
  ...config,
  ...(config.env && { env: withSecrets(rholet, { ...config.env }) }),
  ...(config.headers && { headers: withSecrets(rholet, config.headers) }),
  ...(config.auth && { auth: { type: "oauth", ...withSecrets(rholet, config.auth) } }),
});

export default definePlugin((rholet) => {
  const servers = new Map<string, Server>();
  const tools = new Map<string, Tools>();
  const toolNames = new ToolNames();
  const prompts = new Map<string, Prompts>();
  const watches = new Map<string, Watch>();
  const changed = new Set<string>();
  const tasks = new Tasks(rholet);
  const skills = new Skills(rholet);
  const guard = new Guard(rholet);
  /** Nobody looks at the screen of a subagent, so servers should give it text. */
  const showsApps = rholet.session.depth === 0;
  const capabilities = {
    elicitation: { form: {}, url: {} },
    extensions: { [TASKS]: {}, [EVENTS]: {}, ...(showsApps && { [APPS]: APP_SETTINGS }) },
  };

  const find = (name: string) => {
    const server = servers.get(name);
    if (server) return server;
    throw new Error(`there is no MCP server ${name}; the servers are ${[...servers.keys()].join(", ")}`);
  };

  const events = new Events(rholet, find);

  const callTool = async (server: Server, tool: any, input: any, options: RequestOptions) => {
    const result = await server.request("tools/call", { name: tool.name, arguments: input }, options);
    return result.resultType === "task" ? tasks.follow(server, watches.get(server.name)!, tool, result, options) : result;
  };

  const apps = new Apps(rholet, { find: (server, name) => tools.get(server.name)!.find(name), call: callTool });

  const callForModel = async (server: Server, tool: any, input: any, options: RequestOptions) => {
    const app = showsApps ? apps.show(server, tool, input) : undefined;
    try {
      const result = await callTool(server, tool, input, options);
      app?.finish({ result });
      return result;
    } catch (error: any) {
      app?.finish({ cancelled: options.signal?.aborted ? "the user cancelled the call" : error.message });
      throw error;
    }
  };

  const offered = new Set<string>();
  /** Registers tools that work for all servers once the first server needs them. */
  const offer = (what: string, needed: unknown, register: () => void) => {
    if (!needed || offered.has(what)) return;
    offered.add(what);
    register();
  };

  const configured: Record<string, any> = rholet.config.servers ?? {};
  const labels = safeNames(Object.keys(configured));

  const add = (name: string, config: McpServer) => {
    const server = new Server(rholet, name, config, capabilities);
    const watch = new Watch(server);
    const own = {
      tools: new Tools(server, callForModel, labels.get(name)!, toolNames),
      prompts: new Prompts(server),
      watch,
    };
    servers.set(name, server);
    tools.set(name, own.tools);
    prompts.set(name, own.prompts);
    watches.set(name, own.watch);

    server.onConnect = async () => {
      await own.tools.refresh();
      await attempt("prompts", own.prompts.refresh());
      await attempt("skills", skills.refresh(server));
      const { resources, completions } = server.offers;
      offer("resources", resources || completions, () => registerResourceTools(rholet, find, watches, skills));
      offer("skills", server.extension(SKILLS), () => registerSkillTools(rholet, find, skills));
      await own.watch.resume();
      await attempt("events", events.refresh(server));
      offer("events", server.extension(EVENTS), () => registerEventTools(rholet, find, events));
      tasks.resume(server, own.watch, (name) => own.tools.find(name));
      events.resume(server);
    };
    const problems = new Map<string, string>();
    /** Lets the rest of the server work when it refuses one part, and tells the user once. */
    const attempt = async (part: string, refreshed: Promise<void>) => {
      try {
        await refreshed;
        problems.delete(part);
      } catch (error: any) {
        if (problems.get(part) === error.message) return;
        problems.set(part, error.message);
        rholet.ui.notify(`MCP server ${name} does not list its ${part}: ${error.message}`, "warning");
      }
    };
    server.onNotification((method, params) => {
      if (method === "notifications/tools/list_changed") attempt("tools", own.tools.refresh());
      if (method === "notifications/prompts/list_changed") attempt("prompts", own.prompts.refresh());
      if (method === "notifications/resources/list_changed") attempt("skills", skills.refresh(server));
      if (method === "notifications/events/list_changed") attempt("events", events.refresh(server));
      if (method === "notifications/resources/updated") changed.add(`${name}: ${params.uri}`);
    });
    return server;
  };

  const describe = (server: Server) => {
    const { connection, name } = server;
    if (!connection) return `${name}: ${server.problem ?? "not connected"}`;
    const { serverInfo, protocolVersion } = connection.server;
    const counts = [`${tools.get(name)!.count} tools`, `${prompts.get(name)!.count} prompts`];
    if (server.extension(SKILLS)) counts.push(`${skills.count(name)} skills`);
    if (server.extension(EVENTS)) counts.push(`${events.types(name).length} events`);
    const title = serverInfo ? `${serverInfo.title ?? serverInfo.name} ${serverInfo.version}, ` : "";
    return `${name}: ${title}protocol ${protocolVersion}, ${counts.join(", ")}`;
  };

  rholet.commands.register({
    name: "mcp",
    description: "Show and sign in to MCP servers",
    async run(args, { signal }) {
      const [action, name, address] = args.trim().split(/\s+/);
      if (!action) {
        const subscriptions = events.describe().map((line) => `subscribed ${line}`);
        return [...[...servers.values()].map(describe), ...subscriptions].join("\n") || "no MCP servers are configured";
      }
      if (action === "apps") return apps.open({ signal });
      if (action === "unsubscribe" && name) {
        await events.unsubscribe(name);
        return `ended ${name}`;
      }
      if (!["login", "logout", "reconnect", "skill"].includes(action) || !name) return USAGE;
      const server = find(name);
      if (action === "skill") return address ? skills.inspect(server, address, { signal }) : skills.describe(name);
      if (action === "login" && address) {
        await server.paste(address);
        return "the address was handed to the waiting sign-in";
      }
      if (action === "login") await server.signIn(undefined, { signal });
      if (action === "logout") {
        const removed = await rholet.mcp.signOut(server.config);
        await server.disconnect();
        tools.get(name)!.clear();
        prompts.get(name)!.clear();
        skills.clear(name);
        server.problem = "signed out";
        return removed ? `signed out of ${name}` : `there was no sign-in to ${name}`;
      }
      await server.disconnect();
      await server.connect();
      return describe(server);
    },
  });

  rholet.hooks.on("model.before", (payload) => {
    const parts = [...servers.values()].flatMap(({ name, connection }) => {
      const instructions = connection?.server.instructions?.trim();
      return instructions ? [`## ${name}\n${instructions.slice(0, MAX_INSTRUCTIONS)}`] : [];
    });
    if (parts.length > 0) parts.unshift("# Notes from MCP servers on how to use their tools");
    const catalog = skills.catalog();
    if (catalog) parts.push(catalog);
    const appStates = apps.context();
    if (appStates) parts.push(appStates);
    if (changed.size > 0) parts.push(`# Watched resources that changed\n${[...changed].join("\n")}`);
    changed.clear();
    if (parts.length > 0) return { system: [payload.system, ...parts].join("\n\n") };
  });

  rholet.hooks.on("tool.access", async ({ name, access }, { signal }) => {
    const deny = (await skills.refuseExecution(name, access, signal)) ?? (await guard.refuse(name, access, signal));
    if (deny) return { deny };
  });

  const connected = Promise.all(
    Object.entries(configured).map(async ([name, config]) => {
      try {
        await add(name, readConfig(rholet, config)).connect();
      } catch (error: any) {
        const level = error instanceof SignInRequired ? "info" : "warning";
        rholet.ui.notify(`MCP server ${name} is unavailable: ${error.message}`, level);
      }
    }),
  );
  rholet.hooks.on("turn.before", async () => void (await connected));
  rholet.hooks.on("command.before", async ({ name }) => {
    if (name.includes(":")) await connected;
  });
});
