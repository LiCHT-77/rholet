import {
  type Block,
  type ModelMessage,
  type ProviderRequest,
  type Response,
  type StreamEvent,
  definePlugin,
} from "@rholet/sdk";

const PROVIDER = "anthropic";
const MAX_TOKENS = 32000;

/** Input cut off by the token limit stays text, which fails validation and tells the model. */
const parseInput = (json: string) => {
  try {
    return json ? JSON.parse(json) : {};
  } catch {
    return json;
  }
};

const toContent = (block: Block): object[] => {
  switch (block.type) {
    case "text":
      return block.text.trim() ? [{ type: "text", text: block.text }] : [];
    case "image":
      return [{ type: "image", source: { type: "base64", media_type: block.media_type, data: block.data } }];
    case "tool_call":
      return [{ type: "tool_use", id: block.id, name: block.name, input: typeof block.input === "object" ? (block.input ?? {}) : {} }];
    case "thinking": {
      const data = block.provider_data;
      if (data?.provider !== PROVIDER) return [];
      return data.redacted
        ? [{ type: "redacted_thinking", data: data.redacted }]
        : [{ type: "thinking", thinking: block.text, signature: data.signature }];
    }
  }
};

const toMessage = (message: ModelMessage) => {
  if (message.role !== "tool") return { role: message.role, content: message.blocks.flatMap(toContent) };
  return {
    role: "user" as const,
    content: message.results.map((result) => ({
      type: "tool_result",
      tool_use_id: result.call_id,
      content: result.content.flatMap(toContent),
      is_error: result.is_error,
    })),
  };
};

const toMessages = (messages: ModelMessage[]) => {
  const merged: { role: "user" | "assistant"; content: any[] }[] = [];
  for (const message of messages.map(toMessage)) {
    if (message.content.length === 0) continue;
    const last = merged.at(-1);
    if (last?.role === message.role) last.content.push(...message.content);
    else merged.push({ ...message });
  }
  const tail = merged.at(-1)?.content;
  const cacheable = tail?.findLastIndex((block) => !block.type.includes("thinking")) ?? -1;
  if (tail && cacheable >= 0) tail[cacheable] = { ...tail[cacheable], cache_control: { type: "ephemeral" } };
  return merged;
};

const apiError = async (response: Response) => {
  const body = await response.text();
  let message = body;
  try {
    message = JSON.parse(body).error.message;
  } catch {}
  const retryable = response.status === 408 || response.status === 429 || response.status >= 500;
  return Object.assign(new Error(`Anthropic API error ${response.status}: ${message}`), { retryable });
};

/** Input and signatures arrive in pieces, which the block keeps until it ends. */
const receiveDelta = (block: any, delta: any): StreamEvent | undefined => {
  if (delta.type === "text_delta") return { type: "text", text: delta.text };
  if (delta.type === "thinking_delta") return { type: "thinking", text: delta.thinking };
  if (delta.type === "signature_delta") block.signature = (block.signature ?? "") + delta.signature;
  else if (delta.type === "input_json_delta") block.json += delta.partial_json;
};

const finishBlock = (block: any): StreamEvent | undefined => {
  switch (block.type) {
    case "tool_use":
      return { type: "tool_call", id: block.id, name: block.name, input: parseInput(block.json) };
    case "thinking":
      return { type: "thinking_data", provider_data: { provider: PROVIDER, signature: block.signature } };
    case "redacted_thinking":
      return { type: "thinking_data", provider_data: { provider: PROVIDER, redacted: block.data } };
  }
};

async function* readStream(response: Response): AsyncGenerator<StreamEvent> {
  const open = new Map<number, any>();
  for await (const { data } of response.events()) {
    const event = JSON.parse(data);
    switch (event.type) {
      case "message_start": {
        const usage = event.message.usage;
        if (typeof event.message.id === "string") yield { type: "response", id: event.message.id };
        yield {
          type: "usage",
          input_tokens: usage.input_tokens ?? 0,
          cache_read_tokens: usage.cache_read_input_tokens ?? 0,
          cache_write_tokens: usage.cache_creation_input_tokens ?? 0,
        };
        break;
      }
      case "content_block_start":
        open.set(event.index, { ...event.content_block, json: "" });
        break;
      case "content_block_delta": {
        const received = receiveDelta(open.get(event.index), event.delta);
        if (received) yield received;
        break;
      }
      case "content_block_stop": {
        const finished = finishBlock(open.get(event.index));
        if (finished) yield finished;
        break;
      }
      case "message_delta":
        yield { type: "usage", output_tokens: event.usage?.output_tokens ?? 0 };
        if (event.delta.stop_reason) yield { type: "stop", reason: event.delta.stop_reason };
        break;
      case "message_stop":
        return;
      case "error":
        throw Object.assign(new Error(`Anthropic API error: ${event.error.message}`), {
          retryable: ["overloaded_error", "api_error", "rate_limit_error"].includes(event.error.type),
        });
    }
  }
  throw Object.assign(new Error("the response ended early"), { retryable: true });
}

export default definePlugin((rholet) => {
  const {
    base_url = "https://api.anthropic.com",
    api_key,
    api_key_env = "ANTHROPIC_API_KEY",
    api_key_command,
    max_tokens = MAX_TOKENS,
    headers: extraHeaders = {},
    extra_body = {},
  } = rholet.config;

  const apiKey = async () => {
    if (api_key) return api_key;
    if (api_key_command) return (await rholet.process.run({ shell: api_key_command })).stdout.trim();
    const key = rholet.env(api_key_env);
    if (!key) throw new Error(`set ${api_key_env}, or plugins.anthropic.config.api_key_command in config.json`);
    return key;
  };
  const headers = async () => ({
    "content-type": "application/json",
    "anthropic-version": "2023-06-01",
    "x-api-key": await apiKey(),
    ...extraHeaders,
  });

  rholet.providers.register({
    id: PROVIDER,
    api: "anthropic-messages",
    async *stream(request: ProviderRequest, { signal }) {
      const body: Record<string, any> = {
        model: request.model,
        max_tokens: request.max_tokens ?? max_tokens,
        stream: true,
        ...(request.system && {
          system: [{ type: "text", text: request.system, cache_control: { type: "ephemeral" } }],
        }),
        messages: toMessages(request.messages),
        ...(request.tools.length > 0 && {
          tools: request.tools.map((tool) => ({
            name: tool.name,
            description: tool.description,
            input_schema: tool.parameters,
          })),
        }),
        ...extra_body,
      };
      if (request.effort === "default") {
        if (body.output_config && typeof body.output_config === "object") {
          const { effort: _effort, ...outputConfig } = body.output_config;
          if (Object.keys(outputConfig).length > 0) body.output_config = outputConfig;
          else delete body.output_config;
        }
      } else if (request.effort) {
        body.output_config = { ...(body.output_config ?? {}), effort: request.effort };
      }
      const response = await rholet.http.fetch(`${base_url}/v1/messages`, {
        method: "POST",
        headers: await headers(),
        signal,
        body: JSON.stringify(body),
      });
      if (!response.ok) throw await apiError(response);
      yield* readStream(response);
    },
    async models({ signal }) {
      const response = await rholet.http.fetch(`${base_url}/v1/models?limit=1000`, {
        headers: await headers(),
        signal,
      });
      if (!response.ok) throw await apiError(response);
      return (await response.json()).data.map((model: { id: string }) => model.id);
    },
  });
});
