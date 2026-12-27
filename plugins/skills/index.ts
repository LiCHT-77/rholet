import { type Disposable, definePlugin } from "@rholet/sdk";

interface Skill {
  name: string;
  description: string;
  location: string;
  directory: string;
}

interface ParsedSkill {
  fields: Record<string, string>;
  body: string;
}

interface Root {
  path: string;
  /** Project skills and their symlinks must resolve inside this directory. */
  boundary?: string;
}

const MAX_RESOURCES = 100;
const MAX_RESOURCE_DEPTH = 4;

const unquote = (value: string) => {
  if (value.startsWith('"') && value.endsWith('"')) {
    try {
      return JSON.parse(value) as string;
    } catch {
      return value.slice(1, -1);
    }
  }
  if (value.startsWith("'") && value.endsWith("'")) return value.slice(1, -1).replace(/''/g, "'");
  return value;
};

/** YAML comments start at an unquoted # that is at the start or follows whitespace. */
const stripComment = (value: string) => {
  let quote: '"' | "'" | undefined;
  for (let i = 0; i < value.length; i++) {
    const char = value[i];
    if (quote === '"') {
      if (char === "\\") i++;
      else if (char === quote) quote = undefined;
    } else if (quote === "'") {
      if (char === quote && value[i + 1] === "'") i++;
      else if (char === quote) quote = undefined;
    } else if (char === '"' || char === "'") {
      quote = char;
    } else if (char === "#" && (i === 0 || /\s/.test(value[i - 1]))) {
      return value.slice(0, i).trimEnd();
    }
  }
  return value;
};

/** Parses the small YAML subset frontmatter uses, including literal and folded scalars. */
const parseSkill = (text: string): ParsedSkill | undefined => {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  if (lines[0] !== "---") return undefined;
  const end = lines.findIndex((line, index) => index > 0 && line === "---");
  if (end < 0) return undefined;

  const yaml = lines.slice(1, end);
  const fields: Record<string, string> = {};
  for (let i = 0; i < yaml.length; i++) {
    const line = yaml[i];
    if (!line.trim() || line.trimStart().startsWith("#")) continue;
    const field = line.match(/^([A-Za-z0-9_-]+):(?:\s*(.*))?$/);
    if (!field) continue;
    const [, key, raw = ""] = field;
    const indicator = raw.split(/\s+/)[0];
    if (["|", "|-", ">", ">-"].includes(indicator)) {
      const parts: string[] = [];
      while (i + 1 < yaml.length && /^\s+/.test(yaml[i + 1])) {
        parts.push(yaml[++i].trim());
      }
      fields[key] = indicator.startsWith(">") ? parts.join(" ").trim() : parts.join("\n").trim();
    } else {
      fields[key] = unquote(stripComment(raw.trim()));
    }
  }
  return { fields, body: lines.slice(end + 1).join("\n").trim() };
};

const escapeXml = (text: string) =>
  text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

const isWithin = (path: string, directory: string) =>
  path === directory || path.startsWith(directory === "/" ? "/" : `${directory}/`);

export default definePlugin(async (rholet) => {
  const configured = rholet.config.directories ?? rholet.config.skills ?? [];
  if (!Array.isArray(configured) || configured.some((path) => typeof path !== "string")) {
    throw new Error("skills.config.directories must be a list of directory paths");
  }

  const project = async () => {
    const directories: string[] = [];
    let boundary = rholet.session.cwd;
    for (let dir = rholet.session.cwd; ; ) {
      directories.unshift(dir);
      if (await rholet.fs.stat(`${dir}/.git`)) {
        boundary = dir;
        break;
      }
      if (dir === "/") {
        directories.splice(0, directories.length, rholet.session.cwd);
        break;
      }
      dir = dir.slice(0, dir.lastIndexOf("/")) || "/";
    }
    return { boundary, directories };
  };

  const info = await project();
  const projectBoundary = await rholet.fs.resolve(info.boundary);
  const roots: Root[] = [
    { path: "~/.agents/skills" },
    { path: `${rholet.paths.config}/skills` },
  ];
  for (const directory of info.directories) {
    roots.push(
      { path: `${directory}/.agents/skills`, boundary: projectBoundary },
      { path: `${directory}/.rholet/skills`, boundary: projectBoundary },
    );
  }
  roots.push(...configured.map((path) => ({ path })));

  const warn = (text: string) => rholet.log.warn(text);

  const discover = async () => {
    const found = new Map<string, Skill>();

    const add = async (location: string, directoryName: string, directory: string) => {
      let text: string;
      try {
        text = await rholet.fs.readText(location);
      } catch (error: any) {
        warn(`cannot read skill ${location}: ${error.message}`);
        return;
      }
      const parsed = parseSkill(text);
      const name = parsed?.fields.name?.trim();
      const description = parsed?.fields.description?.trim();
      if (!parsed || !name || !description) {
        warn(`skipping ${location}: SKILL.md needs frontmatter with a name and a description`);
        return;
      }
      if (name !== directoryName) warn(`${location}: skill name ${name} does not match directory ${directoryName}`);
      const existing = found.get(name);
      if (existing) warn(`skill ${name} at ${location} shadows ${existing.location}`);
      found.set(name, { name, description, location, directory });
    };

    const candidate = async (path: string, directoryName: string, boundary?: string) => {
      try {
        if ((await rholet.fs.stat(path))?.type !== "file") return false;
        const location = await rholet.fs.resolve(path);
        const directory = await rholet.fs.resolve(path.slice(0, -"/SKILL.md".length));
        if (boundary && (!isWithin(location, boundary) || !isWithin(directory, boundary))) {
          warn(`skipping ${path}: it resolves outside ${boundary}`);
          return true;
        }
        await add(location, directoryName, directory);
        return true;
      } catch (error: any) {
        warn(`cannot inspect skill ${path}: ${error.message}`);
        return false;
      }
    };

    const scan = async (root: Root) => {
      const resolved = root.path;
      let stat;
      try {
        stat = await rholet.fs.stat(resolved);
      } catch (error: any) {
        warn(`cannot inspect skills in ${resolved}: ${error.message}`);
        return;
      }
      if (stat?.type !== "directory") return;
      const name = resolved.split("/").pop() ?? "";
      if (await candidate(`${resolved}/SKILL.md`, name, root.boundary)) return;
      let entries: { name: string; type: "file" | "directory" }[];
      try {
        entries = await rholet.fs.list(resolved);
      } catch (error: any) {
        warn(`cannot scan skills in ${resolved}: ${error.message}`);
        return;
      }
      for (const entry of entries.filter((entry) => entry.type === "directory")) {
        await candidate(`${resolved}/${entry.name}/SKILL.md`, entry.name, root.boundary);
      }
    };

    const scanned = new Set<string>();
    for (const root of roots) {
      let resolved: string;
      try {
        resolved = await rholet.fs.resolve(root.path);
      } catch (error: any) {
        warn(`cannot resolve skills in ${root.path}: ${error.message}`);
        continue;
      }
      if (root.boundary && !isWithin(resolved, root.boundary)) {
        warn(`skipping skills in ${root.path}: it resolves outside ${root.boundary}`);
        continue;
      }
      if (scanned.has(resolved)) continue;
      scanned.add(resolved);
      await scan({ ...root, path: resolved });
    }
    return found;
  };

  const catalog = () => {
    const entries = [...skills.values()]
      .sort((a, b) => a.name.localeCompare(b.name))
      .map(
        (skill) => `  <skill>
    <name>${escapeXml(skill.name)}</name>
    <description>${escapeXml(skill.description)}</description>
    <location>${escapeXml(skill.location)}</location>
  </skill>`,
      )
      .join("\n");
    return `The following skills provide specialized instructions for specific tasks.
When a task matches a skill's description, call activate_skill with the skill's exact name before proceeding.
When a skill references relative paths, resolve them against the skill directory returned by activate_skill.

<available_skills>
${entries}
</available_skills>`;
  };

  const resources = async (directory: string) => {
    const base = await rholet.fs.resolve(directory);
    const found: string[] = [];
    const seen = new Set([base]);
    const walk = async (directory: string, prefix: string, depth: number): Promise<void> => {
      if (depth > MAX_RESOURCE_DEPTH || found.length >= MAX_RESOURCES) return;
      let entries: { name: string; type: "file" | "directory" }[];
      try {
        entries = await rholet.fs.list(directory);
      } catch {
        return;
      }
      for (const entry of entries) {
        if (found.length >= MAX_RESOURCES) return;
        if (entry.name === ".git" || entry.name === "node_modules") continue;
        const path = `${directory}/${entry.name}`;
        const relative = `${prefix}${entry.name}`;
        if (entry.type === "directory") {
          let resolved: string;
          try {
            resolved = await rholet.fs.resolve(path);
          } catch {
            continue;
          }
          if (!isWithin(resolved, base)) {
            warn(`skipping resources in ${path}: they resolve outside ${base}`);
            continue;
          }
          if (seen.has(resolved)) continue;
          seen.add(resolved);
          await walk(resolved, `${relative}/`, depth + 1);
        } else if (entry.name !== "SKILL.md") {
          found.push(relative);
        }
      }
    };
    await walk(base, "", 0);
    return found;
  };

  const activate = async (name: string) => {
    const skill = skills.get(name);
    if (!skill) throw new Error(`there is no skill named ${name}`);
    const text = await rholet.fs.readText(skill.location);
    const body = parseSkill(text)?.body ?? text.trim();
    const files = await resources(skill.directory);
    const listing = files.length
      ? `\n<skill_resources>\n${files.map((file) => `  <file>${escapeXml(file)}</file>`).join("\n")}\n</skill_resources>`
      : "";
    return `<skill_content name="${escapeXml(skill.name)}">
${body}

Skill directory: ${skill.directory}
Relative paths in this skill are relative to the skill directory.
${listing}
</skill_content>`;
  };

  const invocation = async (name: string, args: string) => {
    const input = args.trim();
    const content = await activate(name);
    const request = input ? `User input:\n${input}` : "The user did not provide additional input.";
    return {
      prompt: `The user invoked the Agent Skill ${JSON.stringify(name)}. Follow these instructions.\n\n${content}\n\n${request}`,
    };
  };

  let skills = new Map<string, Skill>();
  let activationTool: Disposable | undefined;
  const skillCommands = new Map<string, { command: Disposable; description: string }>();
  let offeredNames = "";
  let offeredCommands = "";

  const syncTool = () => {
    const names = [...skills.keys()].sort();
    const signature = names.join("\n");
    if (signature === offeredNames) return;
    activationTool?.dispose();
    activationTool = undefined;
    offeredNames = signature;
    if (names.length === 0) return;
    activationTool = rholet.tools.register({
      name: "activate_skill",
      description: "Load the full instructions of an available Agent Skill. Use it when a task matches the skill catalog.",
      parameters: {
        type: "object",
        properties: {
          name: {
            type: "string",
            enum: names,
            description: "Exact skill name from the catalog",
          },
        },
        required: ["name"],
        additionalProperties: false,
      },
      parallel: true,
      permission: ({ name }) => {
        const skill = skills.get(name);
        return {
          kind: "read",
          path: skill?.location,
          paths: skill ? [skill.directory] : undefined,
          title: `activate skill ${name}`,
        };
      },
      run: ({ name }) => activate(name),
    });
  };

  const syncCommands = () => {
    const entries = [...skills.values()].sort((a, b) => a.name.localeCompare(b.name));
    const reserved = new Set(
      rholet.commands
        .list()
        .filter((command) => command.plugin !== rholet.plugin.name)
        .map((command) => command.name),
    );
    const signature = JSON.stringify({
      skills: entries.map((skill) => [skill.name, skill.description]),
      reserved: [...reserved].sort(),
    });
    if (signature === offeredCommands) return;
    offeredCommands = signature;

    const desired = new Map<string, string>();
    for (const skill of entries) {
      if (/\s/.test(skill.name)) {
        warn(`skill ${skill.name} cannot be a slash command because its name contains whitespace`);
        continue;
      }
      if (reserved.has(skill.name)) {
        warn(`skill ${skill.name} is not a slash command because /${skill.name} already exists`);
        continue;
      }
      desired.set(skill.name, skill.description);
    }

    for (const [name, registered] of [...skillCommands]) {
      if (desired.has(name)) continue;
      registered.command.dispose();
      skillCommands.delete(name);
    }
    for (const [name, description] of desired) {
      const existing = skillCommands.get(name);
      if (existing?.description === description) continue;
      existing?.command.dispose();
      try {
        const command = rholet.commands.register({
          name,
          description,
          run: (args) => invocation(name, args),
        });
        skillCommands.set(name, { command, description });
      } catch (error: any) {
        warn(`cannot register skill /${name}: ${error.message}`);
      }
    }
  };

  const refresh = async () => {
    try {
      skills = await discover();
    } catch (error: any) {
      warn(`cannot refresh skills: ${error.message}`);
    }
    syncTool();
    syncCommands();
  };

  await refresh();
  rholet.hooks.on("command.before", refresh);
  rholet.hooks.on("turn.before", refresh);

  rholet.hooks.on("model.before", (payload) => {
    if (skills.size === 0) return undefined;
    return { system: `${payload.system}\n\n${catalog()}` };
  });
});
