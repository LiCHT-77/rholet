import type { ElicitationResult, ElicitationSchema, Rholet } from "@rholet/sdk";

const OBJECT_KEYS = ["type", "title", "description", "properties", "required"];
const PROPERTY_KEYS: Record<string, string[]> = {
  string: ["minLength", "maxLength", "format", "default", "enum", "oneOf"],
  number: ["minimum", "maximum", "default"],
  integer: ["minimum", "maximum", "default"],
  boolean: ["default"],
  array: ["minItems", "maxItems", "items", "default"],
};
const FORMATS = ["email", "uri", "date", "date-time"];

const pick = (object: any, keys: string[]) =>
  Object.fromEntries(keys.filter((key) => object[key] !== undefined).map((key) => [key, object[key]]));

const property = (schema: any) => {
  const kept: any = pick(schema, ["type", "title", "description", ...(PROPERTY_KEYS[schema.type] ?? [])]);
  if (kept.format && !FORMATS.includes(kept.format)) delete kept.format;
  if (schema.enum && schema.enumNames) {
    kept.oneOf = schema.enum.map((value: string, i: number) => ({ const: value, title: schema.enumNames[i] ?? value }));
    delete kept.enum;
  }
  if (kept.items) kept.items = pick(kept.items, ["type", "enum", "anyOf"]);
  if (kept.items?.anyOf) delete kept.items.type;
  return kept;
};

/** The part of an MCP form that Rholet's forms have. What is dropped only narrows what the user may enter. */
export const formSchema = (schema: any): ElicitationSchema =>
  ({
    ...pick(schema, OBJECT_KEYS),
    properties: Object.fromEntries(
      Object.entries(schema.properties ?? {}).map(([name, value]) => [name, property(value)]),
    ),
  }) as ElicitationSchema;

/** Asks the user on behalf of a server. The message always names the server. */
export const elicit = async (
  rholet: Rholet,
  server: string,
  params: any,
  options: { callId?: string; signal?: AbortSignal },
): Promise<ElicitationResult> => {
  const common = { message: `[${server}] ${params.message}`, call_id: options.callId };
  const request =
    params.mode === "url"
      ? { ...common, url: params.url }
      : { ...common, requested_schema: formSchema(params.requestedSchema) };
  try {
    return await rholet.elicitations.request(request, { signal: options.signal });
  } catch (error: any) {
    if (options.signal?.aborted) throw error;
    rholet.ui.notify(`MCP server ${server} asked for input that cannot be shown: ${error.message}`, "warning");
    return { action: "cancel" };
  }
};
