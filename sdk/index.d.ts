export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

export interface Disposable {
  dispose(): void;
}

export interface CallOptions {
  signal?: AbortSignal;
}

export interface ModelCallOptions extends CallOptions {
  /** Turn whose trace should include this call. Context plugins receive this from the host. */
  turn_id?: string;
}

/**
 * Runs when the plugin loads. Besides session processes, `rh login` and `rh logout`
 * load provider plugins in a limited CLI host to read the `auth` they register.
 * In that host, session-scoped operations are unavailable and `session.id` is empty.
 */
export type Setup = (rholet: Rholet) => void | Promise<void>;
export function definePlugin(setup: Setup): Setup;

export interface Rholet {
  readonly plugin: { readonly name: string; readonly version: string };
  /** `plugins.<name>.config` from config.json. */
  readonly config: any;
  readonly paths: { readonly config: string };
  readonly session: {
    readonly id: string;
    readonly cwd: string;
    readonly parent: string | null;
    /** 0 for a session started by a user, 1 for its subagents, and so on. */
    readonly depth: number;
    readonly created_at: number;
    readonly model?: string;
    readonly effort?: string;
    readonly title?: string;
  };
  readonly tools: {
    register(tool: Tool): Disposable;
    list(): ToolDefinition[];
  };
  /** Runs one JavaScript script in the codemode sandbox. */
  readonly codemode: {
    run(request: { script: string }, options?: CallOptions): Promise<{ content: Block[]; is_error: boolean }>;
  };
  readonly providers: { register(provider: Provider): Disposable };
  /** Active only when `slots.loop` in config.json names this plugin. A loop reports a limit it
   * deliberately stopped at by throwing an Error named `TurnIncompleteError` with a stable reason
   * such as `max_steps` or `max_tokens` as its message; other errors fail the turn. */
  readonly loop: { register(loop: { run(turn: Turn): Promise<void> }): Disposable };
  /** Active only when `slots.context` in config.json names this plugin. */
  readonly context: {
    register(context: {
      build(
        request: {
          messages: ModelMessage[];
          /** True when the host omitted everything through the previous `covers_until`. */
          covered?: boolean;
          /** Turn whose context is being built, when the build belongs to one. */
          turn_id?: string;
          /** Tool definitions that will accompany generation, after `model.prepare` hooks. */
          tools?: ToolDefinition[];
          /** System text the host appends after the build. Count it in the budget, but do not return it. */
          system_suffix?: string;
        },
        options: { signal: AbortSignal },
      ): Promise<ContextBuild> | ContextBuild;
    }): Disposable;
  };
  /** Active only when `slots.permissions` in config.json names this plugin. */
  readonly permissions: { register(policy: PermissionPolicy): Disposable };
  readonly commands: {
    register(command: Command): Disposable;
    list(): { name: string; description: string; plugin: string }[];
  };
  readonly hooks: {
    on<K extends keyof Hooks>(
      name: K,
      handler: (
        payload: Hooks[K]["payload"],
        options: { signal: AbortSignal },
      ) => Hooks[K]["patch"] | void | Promise<Hooks[K]["patch"] | void>,
    ): Disposable;
  };
  readonly events: {
    /** `type` is an event type of the public API, or `*` for all of them. */
    on(type: string, handler: (event: SessionEvent) => void | Promise<void>): Disposable;
    /** Sends a `custom` event to every connected client. */
    emit(name: string, payload?: Json): void;
  };
  /** Methods clients reach through `plugin.call`. */
  readonly rpc: {
    expose(method: string, handler: (params: any, options: { signal: AbortSignal }) => unknown): Disposable;
  };
  /** Values stored with the session. They survive a restart of the session process. */
  readonly state: {
    get<T = any>(key: string): T | undefined;
    set(key: string, value: unknown): void;
    delete(key: string): void;
  };
  readonly model: {
    /** Calls a model without touching the conversation. */
    complete(request: CompletionRequest, options?: ModelCallOptions): Promise<ChatMessage>;
    list(): Promise<string[]>;
  };
  readonly approvals: {
    /** Waits until a client answers, for as long as that takes. */
    request(request: { title: string; detail?: string; reason?: string }, options?: CallOptions): Promise<Decision>;
  };
  readonly elicitations: {
    /**
     * Shows an input form, or a page to open in the browser, and waits until a client answers.
     * A form is never for credentials. Accepting a page means the user agreed to open it, not that they finished there.
     */
    request(request: ElicitationRequest, options?: CallOptions): Promise<ElicitationResult>;
  };
  readonly sessions: Sessions;
  /** Connections to Model Context Protocol servers. */
  readonly mcp: Mcp;
  readonly schema: {
    /** Explains the first mismatch with a JSON Schema (2020-12 by default). `what` names the value in the text. */
    validate(schema: unknown, value: unknown, what?: string): string | undefined;
  };
  /** Accounts the user signed in to with `rh login <provider>`. */
  readonly accounts: { get(name: string, options?: CallOptions): Promise<Account> };
  readonly fs: FileSystem;
  readonly process: Processes;
  readonly exec: Execs;
  readonly http: { fetch(url: string, options?: FetchOptions): Promise<Response> };
  readonly ui: { notify(text: string, level?: "info" | "warning" | "error"): void };
  /** Writes to the log file of the session process. */
  readonly log: Record<"debug" | "info" | "warn" | "error", (...args: unknown[]) => void>;
  /** The conversation so far. */
  messages(): ModelMessage[];
  updateSession(patch: { title?: string; model?: string; effort?: string }): void;
  env(name: string): string | undefined;
  sleep(ms: number, options?: CallOptions): Promise<void>;
}

export type McpServer = {
  /** How long to wait for an answer that shows no progress. */
  timeout_seconds?: number;
  /** Skips the probe for the current protocol and starts with this version. */
  protocol_version?: string;
} & (
  | { command: string; args?: string[]; env?: Record<string, string>; cwd?: string }
  | { url: string; headers?: Record<string, string>; auth?: McpAuth; allow_private_addresses?: boolean }
);

export type McpAuth =
  | {
      type: "oauth";
      /** A client registered with the authorization server ahead of time. Signing in needs this or `client_metadata_url`. */
      client_id?: string;
      client_secret?: string;
      /** HTTPS address of a client ID metadata document, for authorization servers that read them. */
      client_metadata_url?: string;
      issuer?: string;
      scopes?: string[];
      redirect_port?: number;
    }
  | {
      type: "client_credentials";
      client_id: string;
      client_secret?: string;
      private_key_pem?: string;
      signing_algorithm?: string;
      issuer?: string;
      scopes?: string[];
    }
  | {
      type: "enterprise";
      client_id: string;
      client_secret?: string;
      issuer?: string;
      scopes?: string[];
      idp: {
        issuer: string;
        client_id: string;
        client_secret?: string;
        token_endpoint?: string;
        redirect_port?: number;
        id_token?: string;
        refresh_token?: string;
      };
    };

export interface Mcp {
  /** `unauthorized` carries the server's `WWW-Authenticate` header, or nothing when it sent none. */
  connect(
    request: { name: string; server: McpServer; client: { name: string; version: string; capabilities: object } },
    options?: CallOptions,
  ): Promise<McpConnection | { unauthorized: string }>;
  signIn(request: { server: McpServer; challenge?: string }, options?: CallOptions): Promise<McpSignIn>;
  /** Forgets the sign-in. `false` means there was none. */
  signOut(server: McpServer): Promise<boolean>;
  /** Serves a browser page, on this machine only, that shows the user interfaces of tools (MCP Apps). */
  openApps(): Promise<McpApps>;
  /**
   * Explains how a file, as `resources/read` returned it, differs from what the entry of its skill says.
   * For SKILL.md that includes the frontmatter.
   */
  verifySkillFile(skill: McpSkill, contents: { uri: string; text?: string; blob?: string }): string | undefined;
}

/** Origins that an MCP App may use, as its server declares them. */
export interface McpAppCsp {
  connectDomains: string[];
  resourceDomains: string[];
  frameDomains: string[];
  baseUriDomains: string[];
}

export type McpAppEvent =
  /** A page connected and shows nothing yet. It takes the place of an earlier one. */
  { type: "opened" } | { type: "closed" } | { type: "message"; message: any };

export interface McpApps {
  /** The address holds a secret: whoever knows it can act for the user on the page. */
  readonly url: string;
  /** Prepares the frame of one app. `csp` is what the frame may reach; `refused` are the entries that name no origin. */
  sandbox(csp: Partial<McpAppCsp>): Promise<{ url: string; csp: McpAppCsp; refused: string[] }>;
  closeSandbox(url: string): Promise<void>;
  /** `false` means that no page is open. */
  send(message: object): Promise<boolean>;
  events(options?: CallOptions): AsyncIterable<McpAppEvent>;
  close(): Promise<void>;
}

export interface McpSkill {
  /** Address of its SKILL.md. */
  uri: string;
  frontmatter: { name: string; description: string; [key: string]: unknown };
  resources: { uri: string; digest: string; size: number }[] | "dynamic";
}

export interface McpError {
  code: number;
  message: string;
  data?: any;
}

export type McpOutcome = { result: any } | { error: McpError } | { unauthorized: string };

export type McpEvent =
  /** The server waits for `respond`. Only servers before 2026-07-28 ask this way. */
  | { type: "elicitation"; id: number; params: any }
  | { type: "withdrawn"; id: number }
  | { type: "progress"; key: string; params: any }
  /** `key` names the request whose stream carried it. */
  | { type: "notification"; method: string; params: any; key?: string | null }
  | { type: "closed"; reason: string };

export interface McpConnection {
  readonly server: {
    protocolVersion: string;
    capabilities: Record<string, any>;
    serverInfo?: { name: string; title?: string; version: string };
    instructions?: string;
  };
  request(method: string, params?: object, options?: McpRequestOptions): Promise<McpOutcome>;
  events(options?: CallOptions): AsyncIterable<McpEvent>;
  respond(id: number, result: object): Promise<void>;
  close(): Promise<void>;
}

export interface McpRequestOptions extends CallOptions {
  /** Names the request in `progress` and `notification` events. */
  key?: string;
  /** Zero waits for as long as the connection lasts. */
  timeoutMs?: number;
  /** Asks the server even when an earlier answer is still valid. */
  fresh?: boolean;
  /** Headers for the parameters that an extension exposes to HTTP intermediaries. */
  headers?: Record<string, string>;
}

export interface McpSignIn {
  /** The page where the user signs in. */
  readonly url: string;
  finished(options?: CallOptions): Promise<void>;
  /** Takes the address the browser ended up at, for a browser on another machine. */
  paste(address: string): Promise<void>;
  close(): Promise<void>;
}

export interface Account {
  /** Changes when the user connects another account. */
  id: string;
  /** OAuth client registration that issued the token. Earlier versions used it as `id`. */
  client_id?: string;
  /** Bearer token that is valid for the next minutes. Get a new one for every request. */
  token: string;
}

export type Block =
  | { type: "text"; text: string }
  | { type: "thinking"; text: string; provider_data?: any }
  | { type: "image"; media_type: string; data: string }
  | { type: "tool_call"; id: string; name: string; input: any };

export type ToolCall = Extract<Block, { type: "tool_call" }>;

export interface ToolResult {
  call_id: string;
  name: string;
  content: Block[];
  is_error: boolean;
}

export type ModelMessage =
  | { role: "user"; id: string; blocks: Block[] }
  | { role: "assistant"; id: string; blocks: Block[] }
  | { role: "tool"; results: ToolResult[] };

export interface Usage {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
}

export interface ChatMessage {
  id: string;
  role: "user" | "assistant";
  blocks: Block[];
  created_at: number;
  /** The queued prompt this user message was made from, if any. */
  prompt_id?: string;
  /** The turn that consumed or generated this message. */
  turn_id?: string;
  model?: string;
  usage?: Usage;
  stop_reason?: string;
}

export interface ToolDefinition {
  name: string;
  description: string;
  /** JSON Schema of the input object. */
  parameters: any;
  parallel: boolean;
}

export type ToolOutput = string | { content: string | Block[]; is_error?: boolean };

export interface Tool {
  name: string;
  description: string;
  /** JSON Schema of the input object. Input that does not match never reaches `run`. */
  parameters: any;
  /** Whether calls may run at the same time as other parallel calls. */
  parallel?: boolean;
  /** What the call would touch. Without it the permission policy sees kind `other`. */
  permission?(input: any): Access | Promise<Access>;
  run(input: any, context: ToolContext): ToolOutput | Promise<ToolOutput>;
}

export interface ToolContext {
  readonly callId: string;
  readonly signal: AbortSignal;
  /** Shows live output to clients. The model only sees the returned value. */
  output(text: string): void;
}

export interface Access {
  kind: "none" | "read" | "write" | "execute" | "network" | "other";
  /** One line that tells the user what the call does. */
  title?: string;
  detail?: string;
  path?: string;
  /** Additional paths the call accesses. Policies evaluate every path together with `path`. */
  paths?: string[];
  command?: string;
  /** Whether the command runs inside a sandbox/confined backend. Policies may use this to relax approval. */
  confined?: boolean;
}

export interface PermissionRequest {
  tool: string;
  input: any;
  access: Access;
}

export interface PermissionPolicy {
  decide(
    request: PermissionRequest,
    options: { signal: AbortSignal },
  ): PermissionDecision | Promise<PermissionDecision>;
  /** Called with the user's answer after `decide` returned `ask`. */
  resolved?(answer: PermissionRequest & { decision: Decision }): void | Promise<void>;
}

export type PermissionDecision = { action: "allow" } | { action: "ask" | "deny"; reason?: string };
export type Decision = "allow" | "allow_always" | "deny";

export type ElicitationRequest = {
  message: string;
  /** Tool call the request belongs to, when it is made while one runs. */
  call_id?: string;
} & (
  | {
      /** Restricted JSON Schema shared by ACP v1 and v2 form mode. `pattern` is intentionally unsupported. */
      requested_schema: ElicitationSchema;
    }
  | {
      /** An `http` or `https` address. It is opened only after the user agreed to the full address. */
      url: string;
    }
);

export interface ElicitationSchema {
  type: "object";
  title?: string;
  description?: string;
  properties: Record<string, ElicitationProperty>;
  required?: string[];
}

export type ElicitationProperty =
  | ElicitationStringProperty
  | ElicitationNumberProperty
  | ElicitationIntegerProperty
  | ElicitationBooleanProperty
  | ElicitationMultiSelectProperty;

interface ElicitationPropertyBase {
  title?: string;
  description?: string;
}

export interface ElicitationChoice {
  const: string;
  title: string;
  description?: string;
}

export interface ElicitationStringProperty extends ElicitationPropertyBase {
  type: "string";
  minLength?: number;
  maxLength?: number;
  format?: "email" | "uri" | "date" | "date-time";
  default?: string;
  enum?: string[];
  oneOf?: ElicitationChoice[];
}

export interface ElicitationNumberProperty extends ElicitationPropertyBase {
  type: "number";
  minimum?: number;
  maximum?: number;
  default?: number;
}

export interface ElicitationIntegerProperty extends ElicitationPropertyBase {
  type: "integer";
  minimum?: number;
  maximum?: number;
  default?: number;
}

export interface ElicitationBooleanProperty extends ElicitationPropertyBase {
  type: "boolean";
  default?: boolean;
}

export interface ElicitationMultiSelectProperty extends ElicitationPropertyBase {
  type: "array";
  minItems?: number;
  maxItems?: number;
  items: {
    /** Required with `enum`; titled `anyOf` items omit it. */
    type?: "string";
    enum?: string[];
    anyOf?: ElicitationChoice[];
  };
  default?: string[];
}

export type ElicitationContentValue = string | number | boolean | string[];
export type ElicitationResult =
  | { action: "accept"; content?: Record<string, ElicitationContentValue> }
  | { action: "decline" | "cancel" };

export interface Context {
  system: string;
  messages: ModelMessage[];
  /** The newest source message represented by this context. The host may omit everything through it next time. */
  covers_until?: string;
}

export interface ContextBuild extends Omit<Context, "messages"> {
  /** `null` with `reuse_messages` asks the host to reuse the request messages without serializing them again. */
  messages: ModelMessage[] | null;
  reuse_messages?: boolean;
}

export interface Turn {
  readonly id: string;
  /** Aborted when the user cancels the turn. */
  readonly signal: AbortSignal;
  messages(): ModelMessage[];
  /** Tool calls of the newest assistant response that do not have a result yet. */
  openCalls(): ToolCall[];
  /** The context plugin's view of the conversation. */
  context(): Promise<Context>;
  /** Moves prompts sent during the turn into the conversation. Returns how many there were. */
  takeQueued(): Promise<number>;
  /** Streams a model response into the conversation. A failed attempt leaves nothing behind. */
  generate(request: CompletionRequest): Promise<ChatMessage>;
  /** Checks permission, runs the tool, and records the result. */
  runTool(call: ToolCall): Promise<ToolResult>;
}

export interface CompletionRequest {
  /** `provider/model`. Defaults to the session's model. */
  model?: string;
  system?: string;
  /** Omit this in a turn to use the context plugin's view without copying it through the loop. */
  messages?: ModelMessage[];
  tools?: ToolDefinition[];
  max_tokens?: number;
  /** Provider-specific reasoning effort. Defaults to the session's effort; `default` asks providers to omit it. */
  effort?: string;
}

export interface ProviderRequest {
  /** The model without the provider prefix. */
  model: string;
  system: string;
  messages: ModelMessage[];
  tools: ToolDefinition[];
  max_tokens?: number;
  /** Provider-specific reasoning effort. Providers treat `default` as no effort. */
  effort?: string;
}

export type StreamEvent =
  | { type: "text"; text: string }
  | { type: "thinking"; text: string }
  /** Closes the open thinking block with data to send back on later requests. */
  | { type: "thinking_data"; provider_data: any }
  | { type: "tool_call"; id: string; name: string; input: any }
  | { type: "response"; id: string }
  | ({ type: "usage" } & Partial<Usage>)
  | { type: "stop"; reason: string };

interface OAuthProviderAuthBase {
  type: "oauth";
  /** Shown to the user, for example `ChatGPT`. */
  display_name: string;
  issuer: string;
  /** OAuth resource indicator, when the authorization server uses one. */
  resource?: string;
  scope: string;
  /** Scope without which the sign-in cannot serve provider requests. */
  required_scope?: string;
  /** Agent name sent while a new dynamic registration is made. */
  agent_name_hint?: string;
  /** Authorization parameter that carries this machine's stable id. */
  host_id_parameter?: string;
  /** Extra static authorization parameters. */
  authorization_params?: Record<string, string>;
  usage_url?: string;
}

/** OpenID Connect authorization-code sign-in with PKCE and refresh tokens. */
export type OAuthProviderAuth = OAuthProviderAuthBase &
  (
    | {
        /** Client id registered with the authorization server ahead of time. */
        client_id: string;
        registration_client_id?: never;
      }
    | {
        client_id?: never;
        /** Client id asked for while the server completes a dynamic registration. */
        registration_client_id: string;
      }
  );

export type ProviderAuth = OAuthProviderAuth;

export interface Provider {
  /** The part of `provider/model` before the slash. */
  id: string;
  /** Machine-wide account sign-in used by `rh login/logout` and `accounts.get`. */
  auth?: ProviderAuth;
  /** API dialect used by the provider, for example `anthropic-messages` or `openai-completions`. */
  api?: string;
  /** Errors with `retryable: true` are retried by the agent loop. */
  stream(request: ProviderRequest, options: { signal: AbortSignal }): AsyncIterable<StreamEvent>;
  /** Model names without the provider prefix. */
  models?(options: { signal: AbortSignal }): Promise<string[]> | string[];
}

export interface CommandPrompt {
  /** Replaces the slash command with this prompt and runs it as a normal user prompt. */
  prompt: string;
}

export interface Command {
  name: string;
  description?: string;
  /** Returned text is shown to whoever ran the command. A `prompt` object expands the command into a user prompt. */
  run(
    args: string,
    options: { signal: AbortSignal },
  ): string | void | CommandPrompt | Promise<string | void | CommandPrompt>;
}

export interface Hooks {
  /** Runs before a slash command is resolved, so plugins can offer commands discovered after startup. */
  "command.before": { payload: { name: string; args: string }; patch: {} };
  "prompt.submit": { payload: { text: string }; patch: { text?: string; deny?: string } };
  "turn.before": { payload: { turn_id: string }; patch: {} };
  "turn.after": { payload: { turn_id: string; outcome: TurnOutcome }; patch: {} };
  /** Runs before context budgeting for a live generation, so plugins can remove tool definitions cheaply. */
  "model.prepare": {
    payload: { tools: ToolDefinition[]; system_suffix: string };
    patch: { tools?: ToolDefinition[]; system_suffix?: string };
  };
  "model.before": {
    payload: Required<Omit<CompletionRequest, "max_tokens" | "effort">> & { max_tokens?: number; effort?: string };
    patch: Partial<CompletionRequest>;
  };
  "tool.before": {
    payload: { call_id: string; name: string; input: any };
    patch: { input?: any; deny?: string };
  };
  /** Runs once it is known what a call would touch, before the permission policy decides. */
  "tool.access": {
    payload: { call_id: string; name: string; input: any; access: Access };
    patch: { deny?: string };
  };
  "tool.after": {
    payload: { call_id: string; name: string; input: any; content: Block[]; is_error: boolean };
    patch: { content?: Block[]; is_error?: boolean };
  };
}

export type TurnOutcome =
  | { type: "completed" | "cancelled" | "interrupted" }
  | { type: "incomplete"; reason: string }
  | { type: "failed"; error: string };

export interface SessionEvent {
  seq: number;
  at: number;
  type: string;
  [key: string]: any;
}

export interface SessionSummary {
  id: string;
  cwd: string;
  title: string | null;
  model: string | null;
  effort?: string | null;
  parent: string | null;
  depth: number;
  created_at: number;
  updated_at: number;
  message_count: number;
  status: "idle" | "running" | "waiting_approval" | "failed" | "stopped";
}

export interface Sessions {
  list(): Promise<SessionSummary[]>;
  /** A session with a `parent` stops, and is deleted, together with it. */
  create(params?: { cwd?: string; model?: string; effort?: string; title?: string; parent?: string }): Promise<{ session_id: string }>;
  stop(id: string): Promise<void>;
  delete(id: string): Promise<void>;
  /** Connects to another session as an ordinary client of the public API. */
  connect(id: string): Promise<SessionConnection>;
}

export interface SessionConnection {
  /** Public session RPC. `session.events` with `{ after, limit }` replays durable state transitions
   * after a missed notification; pass the opaque `next_after` cursor returned by the previous page.
   * If journal compaction resets it, `cursor_reset` is true and the page restarts from the current
   * generation. Volatile streaming text is intentionally not replayable. */
  call<T = any>(method: string, params?: Json | object, options?: CallOptions): Promise<T>;
  /** Events after a `session.subscribe` call. Ends when the session stops. */
  events(options?: CallOptions): AsyncIterable<SessionEvent>;
  close(): void;
}

/** Relative paths start at the session's working directory. */
export interface FileSystem {
  readText(path: string): Promise<string>;
  readBase64(path: string): Promise<string>;
  /** Creates missing parent directories. */
  writeText(path: string, text: string): Promise<void>;
  stat(path: string): Promise<{ type: "file" | "directory"; size: number; modified_at: number } | null>;
  list(path: string): Promise<{ name: string; type: "file" | "directory" }[]>;
  mkdir(path: string): Promise<void>;
  remove(path: string): Promise<void>;
  /** The absolute path with symlinks followed, also for a file that does not exist yet. */
  resolve(path: string): Promise<string>;
  /** Honors .gitignore. A pattern without a slash matches at any depth. */
  glob(
    pattern: string,
    options?: { path?: string; limit?: number } & CallOptions,
  ): Promise<{ paths: string[]; truncated: boolean }>;
  /** Honors .gitignore and skips binary files. */
  grep(
    pattern: string,
    options?: { path?: string; glob?: string; ignoreCase?: boolean; limit?: number } & CallOptions,
  ): Promise<{ matches: { path: string; line: number; text: string }[]; truncated: boolean }>;
}

export type SpawnOptions = ({ command: string; args?: string[] } | { shell: string }) & {
  cwd?: string;
  env?: Record<string, string>;
};

export interface ProcessResult {
  code: number | null;
  signal: number | null;
  stdout: string;
  stderr: string;
  /** Whether output beyond `maxOutput` characters per stream was dropped from its start. */
  truncated: boolean;
  timedOut: boolean;
}

export type OutputChunk = { stream: "stdout" | "stderr"; text: string; exit?: undefined };

export interface Processes {
  run(
    options: SpawnOptions & {
      input?: string;
      timeoutMs?: number;
      maxOutput?: number;
      onOutput?(chunk: OutputChunk): void;
    } & CallOptions,
  ): Promise<ProcessResult>;
  spawn(options: SpawnOptions): Promise<ChildProcess>;
}

export interface ChildProcess {
  readonly pid: number;
  read(options?: CallOptions): Promise<OutputChunk | { exit: { code: number | null; signal: number | null } }>;
  write(text: string): Promise<void>;
  closeStdin(): Promise<void>;
  /** Asks the process group to stop, and forces it after two seconds. */
  kill(): Promise<void>;
  /** Kills the process group if it still runs and releases the handle. */
  dispose(): void;
}


export type ExecStatus = "running" | "exited" | "stopped" | "interrupted";

export interface ExecInfo {
  id: string;
  pid: number;
  command: string;
  cwd: string;
  log_path: string;
  status: ExecStatus;
  /** First output persistence failure. Output after it is not in the log. */
  log_error?: string;
  exit_code?: number;
  exit_signal?: number;
  started_at: number;
  finished_at?: number;
}

export type ExecWaitReason = "output" | "exited" | "stopped" | "interrupted" | "timeout" | "prompt";

export interface ExecOutput {
  text: string;
  offset: number;
  next_offset: number;
  total_bytes: number;
  truncated: boolean;
}

/** Session-owned executions. They keep running after a tool call stops waiting, write their full
 * output to `log_path`, and are stopped when the session ends. */
export interface Execs {
  start(options: SpawnOptions): Promise<ExecInfo>;
  /** Wakes for output after `offset`, process end, timeout, or a queued user prompt. */
  wait(
    execId: string,
    options?: { timeoutMs?: number; offset?: number } & CallOptions,
  ): Promise<{ exec: ExecInfo; reason: ExecWaitReason }>;
  /** Reads output. Without `offset` this is a bounded head+tail snapshot of the whole log. */
  read(execId: string, options?: { offset?: number; maxOutput?: number } & CallOptions): Promise<ExecOutput>;
  stop(execId: string): Promise<ExecInfo>;
  list(): Promise<ExecInfo[]>;
}

export interface FetchOptions extends CallOptions {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
  timeoutMs?: number;
}

export interface Response {
  readonly status: number;
  readonly ok: boolean;
  /** Names are lower case. */
  readonly headers: Record<string, string>;
  text(): Promise<string>;
  json(): Promise<any>;
  chunks(): AsyncIterable<string>;
  lines(): AsyncIterable<string>;
  /** Server-sent events. */
  events(): AsyncIterable<{ event: string; data: string }>;
}

declare global {
  interface AbortSignal {
    readonly aborted: boolean;
    readonly reason: any;
    addEventListener(type: "abort", listener: () => void): void;
    removeEventListener(type: "abort", listener: () => void): void;
    throwIfAborted(): void;
  }
  class AbortController {
    readonly signal: AbortSignal;
    abort(reason?: unknown): void;
  }
  const console: Record<"debug" | "info" | "log" | "warn" | "error", (...args: unknown[]) => void>;
  function setTimeout(callback: (...args: any[]) => void, ms?: number, ...args: any[]): number;
  function setInterval(callback: (...args: any[]) => void, ms?: number, ...args: any[]): number;
  function clearTimeout(id: number | undefined): void;
  function clearInterval(id: number | undefined): void;
}
