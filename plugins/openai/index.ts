import {
  type Block,
  type ModelMessage,
  type ProviderRequest,
  type Response,
  type Rholet,
  type StreamEvent,
  definePlugin,
} from "@rholet/sdk";

interface Endpoint {
  base_url: string;
  api_key?: string;
  api_key_env?: string;
  api_key_command?: string;
  headers?: Record<string, string>;
  extra_body?: object;
}

/** Input cut off by the token limit stays text, which fails validation and tells the model. */
const parseInput = (json: string) => {
  try {
    return json ? JSON.parse(json) : {};
  } catch {
    return json;
  }
};

const textOf = (blocks: Block[]) =>
  blocks
    .filter((block) => block.type === "text")
    .map((block) => block.text)
    .join("\n");

const toParts = (blocks: Block[]) =>
  blocks.flatMap((block): object[] => {
    if (block.type === "text") return [{ type: "text", text: block.text }];
    if (block.type !== "image") return [];
    return [{ type: "image_url", image_url: { url: `data:${block.media_type};base64,${block.data}` } }];
  });

const toMessages = (message: ModelMessage): object[] => {
  switch (message.role) {
    case "user":
      return [{ role: "user", content: toParts(message.blocks) }];
    case "assistant": {
      const calls = message.blocks.filter((block) => block.type === "tool_call");
      const text = textOf(message.blocks);
      if (!text && calls.length === 0) return [];
      return [
        {
          role: "assistant",
          content: text || null,
          ...(calls.length > 0 && {
            tool_calls: calls.map((call) => ({
              id: call.id,
              type: "function",
              function: { name: call.name, arguments: JSON.stringify(typeof call.input === "object" ? (call.input ?? {}) : {}) },
            })),
          }),
        },
      ];
    }
    case "tool": {
      const images = message.results.flatMap((result) => result.content.filter((block) => block.type === "image"));
      return [
        ...message.results.map((result) => ({
          role: "tool",
          tool_call_id: result.call_id,
          content: (result.is_error ? "Error: " : "") + (textOf(result.content) || "(no text output)"),
        })),
        ...(images.length > 0 ? [{ role: "user", content: toParts(images) }] : []),
      ];
    }
  }
};

const apiError = async (id: string, response: Response) => {
  const body = await response.text();
  let message = body;
  try {
    message = JSON.parse(body).error.message ?? body;
  } catch {}
  const retryable = response.status === 408 || response.status === 429 || response.status >= 500;
  return Object.assign(new Error(`${id} API error ${response.status}: ${message}`), { retryable });
};

const STOP_REASONS: Record<string, string> = { stop: "end_turn", tool_calls: "tool_use", length: "max_tokens" };

type Calls = Map<number, { id: string; name: string; json: string }>;

/** A tool call arrives in parts. */
const collectCalls = (calls: Calls, parts: any[]) => {
  for (const part of parts) {
    const index = part.index ?? calls.size;
    const call = calls.get(index) ?? { id: "", name: "", json: "" };
    call.id ||= part.id ?? "";
    call.name ||= part.function?.name ?? "";
    call.json += part.function?.arguments ?? "";
    calls.set(index, call);
  }
};

const toUsage = (usage: any): StreamEvent => {
  const cached = usage.prompt_tokens_details?.cached_tokens ?? 0;
  return {
    type: "usage",
    input_tokens: (usage.prompt_tokens ?? 0) - cached,
    output_tokens: usage.completion_tokens ?? 0,
    cache_read_tokens: cached,
  };
};

function* toText(delta: any): Generator<StreamEvent> {
  const thinking = delta.reasoning_content ?? delta.reasoning;
  if (thinking) yield { type: "thinking", text: thinking };
  if (delta.content) yield { type: "text", text: delta.content };
}

async function* readStream(response: Response): AsyncGenerator<StreamEvent> {
  const calls: Calls = new Map();
  let response_id: string | undefined;
  let reason: string | undefined;
  for await (const { data } of response.events()) {
    if (data === "[DONE]") break;
    const chunk = JSON.parse(data);
    if (chunk.error) throw Object.assign(new Error(chunk.error.message), { retryable: true });
    if (!response_id && typeof chunk.id === "string") {
      const id = chunk.id;
      response_id = id;
      yield { type: "response", id };
    }
    if (chunk.usage) yield toUsage(chunk.usage);
    const choice = chunk.choices?.[0];
    if (!choice) continue;
    const { delta = {} } = choice;
    yield* toText(delta);
    collectCalls(calls, delta.tool_calls ?? []);
    if (choice.finish_reason) reason = choice.finish_reason;
  }
  if (!reason) throw Object.assign(new Error("the response ended early"), { retryable: true });
  for (const [index, call] of calls) {
    yield {
      type: "tool_call",
      id: call.id || `call_${index}`,
      name: call.name,
      input: parseInput(call.json),
    };
  }
  yield { type: "stop", reason: STOP_REASONS[reason] ?? reason };
}

const NON_CHAT_MODEL =
  /(?:^|\/)(?:text-embedding-(?:\d|ada-)|whisper-(?:\d|large)|tts-\d|dall-e-\d|(?:gpt|chatgpt)-image-(?:\d|latest)|(?:omni|text)-moderation-(?:\d|latest|stable)|(?:babbage|davinci)-\d|sora-\d|gpt-realtime(?:-|$)|gpt-4o-(?:mini-)?(?:realtime|transcribe|tts)(?:-|$))/i;

const register = (rholet: Rholet, id: string, endpoint: Endpoint) => {
  const apiKey = async () => {
    if (endpoint.api_key) return endpoint.api_key;
    if (endpoint.api_key_command) {
      return (await rholet.process.run({ shell: endpoint.api_key_command })).stdout.trim();
    }
    if (!endpoint.api_key_env) return undefined;
    const key = rholet.env(endpoint.api_key_env);
    if (!key) throw new Error(`set ${endpoint.api_key_env} to use ${id} models`);
    return key;
  };
  const headers = async () => {
    const key = await apiKey();
    return {
      "content-type": "application/json",
      ...(key && { authorization: `Bearer ${key}` }),
      ...endpoint.headers,
    };
  };

  rholet.providers.register({
    id,
    api: "openai-completions",
    async *stream(request: ProviderRequest, { signal }) {
      const body: Record<string, any> = {
        model: request.model,
        stream: true,
        stream_options: { include_usage: true },
        ...(request.max_tokens && { max_completion_tokens: request.max_tokens }),
        messages: [
          ...(request.system ? [{ role: "system", content: request.system }] : []),
          ...request.messages.flatMap(toMessages),
        ],
        ...(request.tools.length > 0 && {
          tools: request.tools.map(({ name, description, parameters }) => ({
            type: "function",
            function: { name, description, parameters },
          })),
        }),
        ...endpoint.extra_body,
      };
      if (request.effort === "default") delete body.reasoning_effort;
      else if (request.effort) body.reasoning_effort = request.effort;
      const response = await rholet.http.fetch(`${endpoint.base_url}/chat/completions`, {
        method: "POST",
        headers: await headers(),
        signal,
        body: JSON.stringify(body),
      });
      if (!response.ok) throw await apiError(id, response);
      yield* readStream(response);
    },
    async models({ signal }) {
      const response = await rholet.http.fetch(`${endpoint.base_url}/models`, { headers: await headers(), signal });
      if (!response.ok) throw await apiError(id, response);
      return (await response.json()).data
        .map((model: { id: string }) => model.id)
        .filter((model: string) => !NON_CHAT_MODEL.test(model));
    },
  });
};

export default definePlugin((rholet) => {
  const { endpoints = {}, ...openai } = rholet.config;
  register(rholet, "openai", {
    base_url: "https://api.openai.com/v1",
    api_key_env: "OPENAI_API_KEY",
    ...openai,
  });
  for (const [id, endpoint] of Object.entries<Endpoint>(endpoints)) register(rholet, id, endpoint);
});
