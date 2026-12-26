import { definePlugin } from "@rholet/sdk";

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
    if (["|", "|-", ">", ">-"].includes(raw)) {
      const parts: string[] = [];
      while (i + 1 < yaml.length && /^\s+/.test(yaml[i + 1])) {
        parts.push(yaml[++i].trim());
      }
      fields[key] = raw.startsWith(">") ? parts.join(" ").trim() : parts.join("\n").trim();
    } else {
      fields[key] = unquote(raw.trim());
    }
  }
  return { fields, body: lines.slice(end + 1).join("\n").trim() };
};

const escapeXml = (text: string) =>
  text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

export default definePlugin(async (rholet) => {
  const configured = rholet.config.directories ?? rholet.config.skills ?? [];
  if (!Array.isArray(configured) || configured.some((path) => typeof path !== "string")) {
    throw new Error("skills.config.directories must be a list of directory paths");
  }

  const project = async () => {
    const directories: string[] = [];
    for (let dir = rholet.session.cwd; ; ) {
      directories.unshift(dir);
      if (await rholet.fs.stat(`${dir}/.git`)) break;
      if (dir === "/") {
        directories.splice(0, directories.length, rholet.session.cwd);
        break;
      }
      dir = dir.slice(0, dir.lastIndexOf("/")) || "/";
    }
    return directories;
  };

  const roots: string[] = ["~/.agents/skills", `${rholet.paths.config}/skills`];
  for (const directory of await project()) {
    roots.push(`${directory}/.agents/skills`, `${directory}/.rholet/skills`);
  }
  roots.push(...configured);

  const skills = new Map<string, Skill>();
  const warn = (text: string) => rholet.log.warn(text);

  const add = async (location: string, directoryName: string) => {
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
    const directory = location.slice(0, -"/SKILL.md".length);
    const existing = skills.get(name);
    if (existing) warn(`skill ${name} at ${location} shadows ${existing.location}`);
    skills.set(name, { name, description, location, directory });
  };

  const scan = async (root: string) => {
    const resolved = await rholet.fs.resolve(root);
    const stat = await rholet.fs.stat(resolved);
    if (stat?.type !== "directory") return;
    if ((await rholet.fs.stat(`${resolved}/SKILL.md`))?.type === "file") {
      const name = resolved.split("/").pop() ?? "";
      await add(`${resolved}/SKILL.md`, name);
      return;
    }
    let entries: { name: string; type: "file" | "directory" }[];
    try {
      entries = await rholet.fs.list(resolved);
    } catch (error: any) {
      warn(`cannot scan skills in ${resolved}: ${error.message}`);
      return;
    }
    for (const entry of entries.filter((entry) => entry.type === "directory")) {
      const location = `${resolved}/${entry.name}/SKILL.md`;
      if ((await rholet.fs.stat(location))?.type === "file") await add(location, entry.name);
    }
  };

  const scanned = new Set<string>();
  for (const root of roots) {
    const resolved = await rholet.fs.resolve(root);
    if (scanned.has(resolved)) continue;
    scanned.add(resolved);
    await scan(resolved);
  }

  if (skills.size === 0) return;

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
    const found: string[] = [];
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
        if (entry.type === "directory") await walk(path, `${relative}/`, depth + 1);
        else if (entry.name !== "SKILL.md") found.push(relative);
      }
    };
    await walk(directory, "", 0);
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

  rholet.hooks.on("model.before", (payload) => ({
    system: `${payload.system ?? ""}\n\n${catalog()}`,
  }));

  rholet.tools.register({
    name: "activate_skill",
    description: "Load the full instructions of an available Agent Skill. Use it when a task matches the skill catalog.",
    parameters: {
      type: "object",
      properties: {
        name: {
          type: "string",
          enum: [...skills.keys()].sort(),
          description: "Exact skill name from the catalog",
        },
      },
      required: ["name"],
      additionalProperties: false,
    },
    parallel: true,
    permission: ({ name }) => {
      const skill = skills.get(name);
      return { kind: "read", path: skill?.location, title: `activate skill ${name}` };
    },
    run: ({ name }) => activate(name),
  });
});
