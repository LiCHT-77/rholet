import {
  type Block,
  type ModelMessage,
  type ProviderAuth,
  type ProviderRequest,
  type Response,
  type StreamEvent,
  type ToolResult,
  definePlugin,
} from "@rholet/sdk";

const PROVIDER = "chatgpt";

interface Item {
  type: string;
  [key: string]: unknown;
}

/** Encrypted reasoning is readable only for the model and the account it was made with. */
interface Origin {
  model: string;
  account: string;
  legacy_account?: string;
}

interface Reasoning extends Origin {
  provider: typeof PROVIDER;
  item: Item;
}

/** Input cut off by the token limit stays text, which fails validation and tells the model. */
const parseInput = (json: string) => {
  try {
    return json ? JSON.parse(json) : {};
  } catch {
    return json;
  }
};

const toContent = (blocks: Block[]) =>
  blocks.flatMap((block): object[] => {
    if (block.type === "text") return [{ type: "input_text", text: block.text }];
    if (block.type !== "image") return [];
    return [{ type: "input_image", detail: "auto", image_url: `data:${block.media_type};base64,${block.data}` }];
  });

const toOutput = (blocks: Block[], origin: Origin) => {
  const phase = blocks.some((block) => block.type === "tool_call") ? "commentary" : "final_answer";
  const items = blocks.flatMap((block): Item[] => {
    switch (block.type) {
      case "text":
        if (!block.text.trim()) return [];
        return [{ type: "message", role: "assistant", phase, content: [{ type: "output_text", text: block.text }] }];
      case "thinking": {
        const data: Reasoning | undefined = block.provider_data;
        const readable =
          data?.provider === PROVIDER &&
          data.model === origin.model &&
          (data.account === origin.account || data.account === origin.legacy_account);
        return readable ? [data.item] : [];
      }
      case "tool_call": {
        const input = typeof block.input === "object" ? (block.input ?? {}) : {};
        return [{ type: "function_call", call_id: block.id, name: block.name, arguments: JSON.stringify(input) }];
      }
      case "image":
        return [];
    }
  });
  // The API refuses reasoning that nothing follows.
  return items.slice(0, items.findLastIndex((item) => item.type !== "reasoning") + 1);
};

const toResult = (result: ToolResult) => {
  const texts = result.content.filter((block) => block.type === "text").map((block) => block.text);
  const images = result.content.filter((block) => block.type === "image");
  const text = (result.is_error ? "Error: " : "") + (texts.join("\n") || "(no text output)");
  return images.length > 0 ? toContent([{ type: "text", text }, ...images]) : text;
};

const toInput = (message: ModelMessage, origin: Origin): Item[] => {
  switch (message.role) {
    case "user":
      return [{ type: "message", role: "user", content: toContent(message.blocks) }];
    case "assistant":
      return toOutput(message.blocks, origin);
    case "tool":
      return message.results.map((result) => ({
        type: "function_call_output",
        call_id: result.call_id,
        output: toResult(result),
      }));
  }
};

const USAGE = "manage usage at https://chatgpt.com/settings/usage";
const ERRORS: Record<string, { retryable: boolean; hint?: string }> = {
  rate_limit_exceeded: { retryable: true },
  server_error: { retryable: true },
  server_is_overloaded: { retryable: true },
  slow_down: { retryable: true },
  subscription_sharing_usage_unavailable: { retryable: true },
  subscription_sharing_user_unavailable: { retryable: true },
  subscription_sharing_usage_limit_exceeded: { retryable: false, hint: USAGE },
  subscription_sharing_workplace_individual_usage_limit_exceeded: {
    retryable: false,
    hint: "the admin of your workspace can raise the limit",
  },
};

const failure = (error: { code?: string; message?: string }, status?: number) => {
  const known = ERRORS[error.code ?? ""];
  const hint = known?.hint ?? (status === 401 ? "run `rh login chatgpt` to sign in again" : undefined);
  const text = [error.message ?? error.code ?? "no explanation was given", hint].filter(Boolean).join("; ");
  const transient = status !== undefined && (status === 408 || status === 429 || status >= 500);
  return Object.assign(new Error(`ChatGPT error${status ? ` ${status}` : ""}: ${text}`), {
    retryable: known?.retryable ?? transient,
  });
};

const httpFailure = async (response: Response) => {
  const text = await response.text();
  try {
    const body = JSON.parse(text);
    return failure(body.error ?? { message: body.detail ?? text }, response.status);
  } catch {
    return failure({ message: text || undefined }, response.status);
  }
};

/** The text and the thinking as they arrive, with a blank line between messages and between summary parts. */
const toText = (event: any, previous: string | undefined): StreamEvent | undefined => {
  switch (event.type) {
    case "response.output_item.added":
      if (event.item.type === "message" && previous === "message") return { type: "text", text: "\n\n" };
      break;
    case "response.output_text.delta":
    case "response.refusal.delta":
      return { type: "text", text: event.delta };
    case "response.reasoning_summary_part.added":
      if (event.summary_index > 0) return { type: "thinking", text: "\n\n" };
      break;
    case "response.reasoning_summary_text.delta":
      return { type: "thinking", text: event.delta };
  }
};

const finishItem = (item: any, origin: Origin): StreamEvent | undefined => {
  if (item.type === "reasoning" && item.encrypted_content) {
    const { type, id, summary, encrypted_content } = item;
    const reasoning: Reasoning = {
      provider: PROVIDER,
      model: origin.model,
      account: origin.account,
      item: { type, id, summary, encrypted_content },
    };
    return { type: "thinking_data", provider_data: reasoning };
  }
  if (item.type === "function_call") {
    return { type: "tool_call", id: item.call_id, name: item.name, input: parseInput(item.arguments) };
  }
};

const stopReason = (cut: string | undefined, called: boolean) => {
  if (cut) return cut === "max_output_tokens" ? "max_tokens" : cut;
  return called ? "tool_use" : "end_turn";
};

const ending = ({ usage, incomplete_details }: any, called: boolean): StreamEvent[] => {
  const cached = usage?.input_tokens_details?.cached_tokens ?? 0;
  return [
    {
      type: "usage",
      input_tokens: (usage?.input_tokens ?? 0) - cached,
      output_tokens: usage?.output_tokens ?? 0,
      cache_read_tokens: cached,
    },
    { type: "stop", reason: stopReason(incomplete_details?.reason, called) },
  ];
};

async function* readStream(response: Response, origin: Origin): AsyncGenerator<StreamEvent> {
  let called = false;
  let previous: string | undefined;
  for await (const { data } of response.events()) {
    const event = JSON.parse(data);
    switch (event.type) {
      case "response.created":
        if (typeof event.response?.id === "string") yield { type: "response", id: event.response.id };
        break;
      case "response.output_item.done": {
        const { item } = event;
        previous = item.type;
        if (item.type === "function_call") called = true;
        const finished = finishItem(item, origin);
        if (finished) yield finished;
        break;
      }
      case "response.completed":
      case "response.incomplete":
        yield* ending(event.response, called);
        return;
      case "response.failed":
        throw failure(event.response.error ?? {});
      case "error":
        throw failure(event.error ?? event);
      default: {
        const text = toText(event, previous);
        if (text) yield text;
      }
    }
  }
  throw Object.assign(new Error("the response ended early"), { retryable: true });
}

export default definePlugin((rholet) => {
  const {
    base_url = "https://api.openai.com/v1",
    headers: extraHeaders = {},
    extra_body = {},
    revoke_retry_base_ms,
  } = rholet.config;
  const auth: ProviderAuth = {
    type: "oauth",
    display_name: "ChatGPT",
    issuer: "https://auth.openai.com",
    resource: "https://api.openai.com/v1",
    scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
    required_scope: "chatgpt.tokens.use.direct",
    registration_client_id: "dynamic_agent_client",
    agent_name_hint: "Rholet",
    host_id_parameter: "ext_agent_host_id",
    usage_url: "https://chatgpt.com/settings/usage",
    ...(revoke_retry_base_ms === undefined ? {} : { revoke_retry_base_ms }),
  };

  const connect = async (signal: AbortSignal) => {
    const { id, client_id, token } = await rholet.accounts.get("chatgpt", { signal });
    return {
      account: id,
      legacy_account: client_id,
      headers: { "content-type": "application/json", authorization: `Bearer ${token}`, ...extraHeaders },
    };
  };

  rholet.providers.register({
    id: PROVIDER,
    api: "openai-responses",
    auth,
    async *stream({ model, system, messages, tools, effort }: ProviderRequest, { signal }) {
      const { account, legacy_account, headers } = await connect(signal);
      const origin = { model, account, legacy_account };
      const body: Record<string, any> = {
        model,
        store: false,
        stream: true,
        include: ["reasoning.encrypted_content"],
        reasoning: { summary: "auto" },
        prompt_cache_key: rholet.session.id,
        input: [
          // With a ChatGPT plan the API refuses functions in the top-level `tools`.
          ...(tools.length > 0
            ? [
                {
                  type: "additional_tools",
                  role: "developer",
                  tools: tools.map(({ name, description, parameters }) => ({
                    type: "function",
                    name,
                    description,
                    parameters,
                    strict: false,
                  })),
                },
              ]
            : []),
          ...(system
            ? [{ type: "message", role: "developer", content: [{ type: "input_text", text: system }] }]
            : []),
          ...messages.flatMap((message) => toInput(message, origin)),
        ],
        ...extra_body,
      };
      if (effort === "default") {
        if (body.reasoning && typeof body.reasoning === "object") {
          const { effort: _effort, ...reasoning } = body.reasoning;
          if (Object.keys(reasoning).length > 0) body.reasoning = reasoning;
          else delete body.reasoning;
        }
      } else if (effort) {
        body.reasoning = { ...(body.reasoning ?? {}), effort };
      }
      const response = await rholet.http.fetch(`${base_url}/responses`, {
        method: "POST",
        headers,
        signal,
        body: JSON.stringify(body),
      });
      if (!response.ok) throw await httpFailure(response);
      yield* readStream(response, origin);
    },
    async models({ signal }) {
      const { headers } = await connect(signal);
      const response = await rholet.http.fetch(`${base_url}/models`, { headers, signal });
      if (!response.ok) throw await httpFailure(response);
      const { models } = await response.json();
      return models
        .filter((model: { visibility: string }) => model.visibility === "list")
        .map((model: { slug: string }) => model.slug);
    },
  });
});
