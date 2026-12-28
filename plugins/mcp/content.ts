import type { Block } from "@rholet/sdk";

const IMAGES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

const size = (base64: string) => `${Math.round((base64.length * 3) / 4 / 1024)} KB`;

const binary = (data: string, type = "application/octet-stream", name = ""): Block =>
  IMAGES.includes(type)
    ? { type: "image", media_type: type, data }
    : { type: "text", text: `[${[name, type, size(data)].filter(Boolean).join(", ")}; it cannot be shown to you]` };

export const resourceBlock = (contents: any): Block =>
  contents.text !== undefined
    ? { type: "text", text: contents.text }
    : binary(contents.blob ?? "", contents.mimeType, contents.uri);

/** JSON in which the order of keys does not matter. */
const canonical = (value: any): string =>
  JSON.stringify(value, (_, item) =>
    item && typeof item === "object" && !Array.isArray(item)
      ? Object.fromEntries(Object.entries(item).sort(([a], [b]) => (a < b ? -1 : 1)))
      : item,
  );

/** Whether a block already shows this value as JSON, the way servers do for older clients. */
export const shows = (block: Block, value: unknown) => {
  if (block.type !== "text") return false;
  try {
    return canonical(JSON.parse(block.text)) === canonical(value);
  } catch {
    return false;
  }
};

/** Content of a tool result or a prompt in the form models take. */
export const toBlock = (content: any): Block => {
  switch (content.type) {
    case "text":
      return { type: "text", text: content.text };
    case "image":
      return binary(content.data, content.mimeType, "image");
    case "audio":
      return binary(content.data, content.mimeType, "audio");
    case "resource":
      return resourceBlock(content.resource);
    case "resource_link": {
      const about = [content.title ?? content.name, content.mimeType, content.description].filter(Boolean).join(", ");
      return { type: "text", text: `[resource ${content.uri}: ${about}; read it with mcp__read_resource]` };
    }
    default:
      return { type: "text", text: JSON.stringify(content) };
  }
};
