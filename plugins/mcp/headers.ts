const ANNOTATION = "x-mcp-header";
const TOKEN = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;
const TYPES = ["string", "integer", "boolean"];
const MAPS = ["properties", "$defs", "definitions", "dependentSchemas", "patternProperties"];
const DATA = ["default", "const", "enum", "examples"];

/** An annotated property: the names that lead to it from the root, and its header. */
interface Mirrored {
  path: string[];
  header: string;
  type: unknown;
}

const isObject = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);

/** Finds the annotations of a schema. Only `properties` leads to values whose place is certain. */
const collect = (schema: unknown, path: string[] | undefined, found: Mirrored[]) => {
  if (Array.isArray(schema)) for (const item of schema) collect(item, undefined, found);
  if (!isObject(schema)) return;
  if (ANNOTATION in schema) {
    if (!path?.length) throw new Error(`${ANNOTATION} is at a place that no argument belongs to for certain`);
    found.push({ path, header: schema[ANNOTATION] as string, type: schema.type });
  }
  for (const [key, value] of Object.entries(schema)) {
    if (key === ANNOTATION || DATA.includes(key)) continue;
    if (!MAPS.includes(key)) collect(value, undefined, found);
    else if (isObject(value)) {
      for (const [name, inner] of Object.entries(value)) {
        collect(inner, key === "properties" && path ? [...path, name] : undefined, found);
      }
    }
  }
};

/** The arguments that a schema wants to see in headers. Throws when it says so in a way that is not allowed. */
export const mirrored = (schema: unknown): Mirrored[] => {
  const found: Mirrored[] = [];
  collect(schema, [], found);
  const taken = new Set<string>();
  for (const { header, type } of found) {
    if (typeof header !== "string" || !TOKEN.test(header)) throw new Error(`${ANNOTATION} has an invalid name`);
    if (!TYPES.includes(type as string)) throw new Error(`${ANNOTATION} ${header} is on something other than a plain value`);
    if (taken.has(header.toLowerCase())) throw new Error(`${ANNOTATION} ${header} is used twice`);
    taken.add(header.toLowerCase());
  }
  return found;
};

export const routingHeaders = (name: string, schema: unknown, input: unknown) => {
  const headers: Record<string, string> = { "Mcp-Name": name };
  for (const { path, header } of mirrored(schema)) {
    const value = path.reduce<any>((inner, key) => inner?.[key], input);
    if (value !== undefined && value !== null) headers[`Mcp-Param-${header}`] = String(value);
  }
  return headers;
};
