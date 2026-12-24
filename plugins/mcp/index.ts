import { type Block, type ChildProcess, type Response, type Rholet, definePlugin } from "@rholet/sdk";

const PROTOCOL = "2025-06-18";

type ServerConfig = {
  timeout_seconds?: number;
} & ({ command: string; args?: string[]; env?: Record<string, string> } | { url: string; headers?: Record<string, string> });

interface Transport {
  /** Sends a message. Responses and server messages arrive through `receive`. */
  send(message: any, signal?: AbortSignal): Promise<void>;
  close(): void;
}

type Receive = (message: any) => void;

class Client {
  #next = 1;
  #pending = new Map<number, { resolve(value: any): void; reject(error: Error): void }>();
  transport!: Transport;

  receive: Receive = (message) => {
    if (message.method !== undefined) {
      if (message.id === undefined) return;
      const reply = message.method === "ping" ? { result: {} } : { error: { code: -32601, message: "not supported" } };
      this.transport.send({ jsonrpc: "2.0", id: message.id, ...reply }).catch(() => {});
      return;
    }
    const entry = this.#pending.get(message.id);
    if (!entry) return;
    this.#pending.delete(message.id);
    if (message.error) entry.reject(new Error(message.error.message));
    else entry.resolve(message.result);
  };

  fail = (error: Error) => {
    for (const entry of this.#pending.values()) entry.reject(error);
    this.#pending.clear();
  };

  request(method: string, params: object, timeoutMs: number, signal?: AbortSignal): Promise<any> {
    const id = this.#next++;
    return new Promise((resolve, reject) => {
      const giveUp = (error: Error) => {
        if (!this.#pending.delete(id)) return;
        settle();
        this.transport
          .send({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: id } })
          .catch(() => {});
        reject(error);
      };
      const timer = setTimeout(() => giveUp(new Error(`${method} timed out`)), timeoutMs);
      const onAbort = () => giveUp(signal!.reason);
      const settle = () => {
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
      };
      signal?.addEventListener("abort", onAbort);
      this.#pending.set(id, {
        resolve: (value) => (settle(), resolve(value)),
        reject: (error) => (settle(), reject(error)),
      });
      this.transport.send({ jsonrpc: "2.0", id, method, params }, signal).catch((error) => {
        if (this.#pending.delete(id)) {
          settle();
          reject(error);
        }
      });
    });
  }

  notify(method: string) {
    return this.transport.send({ jsonrpc: "2.0", method });
  }
}

const stdio = async (
  rholet: Rholet,
  name: string,
  config: Extract<ServerConfig, { command: string }>,
  client: Client,
): Promise<Transport> => {
  const child: ChildProcess = await rholet.process.spawn(config);
  const pump = async () => {
    let rest = "";
    for (;;) {
      const chunk = await child.read();
      if ("exit" in chunk && chunk.exit) return client.fail(new Error(`MCP server ${name} exited`));
      if (chunk.stream === "stderr") {
        rholet.log.info(`[${name}]`, chunk.text.trimEnd());
        continue;
      }
      const lines = (rest + chunk.text).split("\n");
      rest = lines.pop()!;
      for (const line of lines) {
        if (!line.trim()) continue;
        try {
          client.receive(JSON.parse(line));
        } catch {
          rholet.log.warn(`[${name}] not JSON:`, line);
        }
      }
    }
  };
  pump().catch((error) => client.fail(error));
  return { send: (message) => child.write(`${JSON.stringify(message)}\n`), close: () => child.dispose() };
};

const streamableHttp = (
  rholet: Rholet,
  config: Extract<ServerConfig, { url: string }>,
  client: Client,
): Transport => {
  let session: string | undefined;
  let initialized = false;
  const read = async (response: Response) => {
    if (response.headers["content-type"]?.startsWith("text/event-stream")) {
      for await (const { data } of response.events()) client.receive(JSON.parse(data));
      return;
    }
    const body = await response.text();
    if (body.trim()) client.receive(JSON.parse(body));
  };
  return {
    async send(message, signal) {
      const response = await rholet.http.fetch(config.url, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
          ...(initialized && { "mcp-protocol-version": PROTOCOL }),
          ...(session && { "mcp-session-id": session }),
          ...config.headers,
        },
        body: JSON.stringify(message),
        signal,
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}: ${(await response.text()).slice(0, 500)}`);
      session = response.headers["mcp-session-id"] ?? session;
      initialized = true;
      await read(response);
    },
    close() {},
  };
};

const toBlock = (content: any): Block => {
  if (content.type === "text") return { type: "text", text: content.text };
  if (content.type === "image") return { type: "image", media_type: content.mimeType, data: content.data };
  return { type: "text", text: content.resource?.text ?? JSON.stringify(content) };
};

export default definePlugin(async (rholet) => {
  const servers: Record<string, ServerConfig> = rholet.config.servers ?? {};

  const connect = async (name: string, config: ServerConfig) => {
    const client = new Client();
    client.transport =
      "url" in config ? streamableHttp(rholet, config, client) : await stdio(rholet, name, config, client);
    const timeout = (config.timeout_seconds ?? 60) * 1000;
    try {
      await client.request(
        "initialize",
        { protocolVersion: PROTOCOL, capabilities: {}, clientInfo: { name: "rholet", version: rholet.plugin.version } },
        Math.min(timeout, 30_000),
      );
      await client.notify("notifications/initialized");
      let cursor: string | undefined;
      do {
        const page = await client.request("tools/list", cursor ? { cursor } : {}, timeout);
        cursor = page.nextCursor;
        for (const tool of page.tools) {
          rholet.tools.register({
            name: `mcp__${name}__${tool.name}`.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 64),
            description: tool.description ?? tool.name,
            parameters: tool.inputSchema,
            parallel: tool.annotations?.readOnlyHint === true,
            permission: (input) => ({
              kind: "other",
              title: `${name}: ${tool.name}`,
              detail: JSON.stringify(input, null, 2),
            }),
            async run(input, { signal }) {
              const result = await client.request("tools/call", { name: tool.name, arguments: input }, timeout, signal);
              return { content: (result.content ?? []).map(toBlock), is_error: result.isError === true };
            },
          });
        }
      } while (cursor);
    } catch (error) {
      client.transport.close();
      throw error;
    }
  };

  await Promise.all(
    Object.entries(servers).map(([name, config]) =>
      connect(name, config).catch((error) =>
        rholet.ui.notify(`MCP server ${name} is unavailable: ${error.message}`, "warning"),
      ),
    ),
  );
});
