use crate::auth;
use crate::config;
use crate::http;
use futures_util::future::{self, BoxFuture};
use rholet_store::Paths;
use rmcp::{
    model::{
        ClientCapabilities, ClientConfig, ClientRequest, ClientResult, CustomRequest, ElicitResult,
        ErrorCode, ErrorData, Implementation, NotificationMetaObject, PaginatedRequestParams, ProgressToken,
        ProtocolVersion, RequestId, ServerNotification, ServerRequest, ServerResult,
    },
    service::{
        ClientInitializeError, ClientLifecycleMode, NotificationContext, Peer, PeerRequestOptions,
        RequestContext, RoleClient, Service, ServiceError, serve_client_with_lifecycle_and_ct,
    },
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        auth::{AuthClient, AuthError},
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    runtime::Handle,
    sync::{self, Notify, mpsc, oneshot, watch},
    time,
};
use tokio_util::sync::CancellationToken;

const EVENT_BUFFER: usize = 1024;
/// Progress keeps a request alive for this many times its timeout.
const MAX_PROGRESS_EXTENSIONS: u32 = 60;

/// How long the SDK waits for the answer to `server/discover` before it sends `initialize`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The newest version that starts with `initialize`.
const NEWEST_LEGACY: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// What this client offers to servers beyond the basic protocol.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ClientFeatures {
    pub name: String,
    pub version: String,
    pub capabilities: Value,
}

/// Something the server started.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The server waits for [`Connection::respond`]. Only servers before 2026-07-28 ask this way.
    Elicitation {
        id: u64,
        params: Value,
    },
    /// The server no longer waits for the answer to this elicitation.
    Withdrawn {
        id: u64,
    },
    /// Progress of the request that was sent with this key.
    Progress {
        key: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
        /// The request whose stream carried it.
        key: Option<String>,
    },
    Closed {
        reason: String,
    },
}

#[derive(Debug, Deserialize)]
pub struct Request {
    pub method: String,
    #[serde(default)]
    pub params: Value,
    /// Names the request in [`Event::Progress`] and [`Event::Notification`].
    pub key: Option<String>,
    /// Zero waits for as long as the connection lasts.
    pub timeout_ms: Option<u64>,
    /// Asks the server even when an earlier answer is still valid.
    #[serde(default)]
    pub fresh: bool,
    /// Headers for the parameters that an extension exposes to HTTP intermediaries.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Result(Value),
    Error(Value),
    /// The server refused the request until the user signs in or grants more. Carries its
    /// `WWW-Authenticate` header.
    Unauthorized(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("sign-in is required")]
    Unauthorized { challenge: Option<String> },
    #[error("{0}")]
    Incompatible(String),
    #[error("{0}")]
    Failed(String),
}

impl From<ClientInitializeError> for ConnectError {
    fn from(e: ClientInitializeError) -> Self {
        if let Some(challenge) = e.auth_challenge() {
            return Self::Unauthorized {
                challenge: Some(challenge.to_owned()),
            };
        }
        if e.is_authorization_required() {
            return Self::Unauthorized { challenge: None };
        }
        if let ClientInitializeError::NoCompatibleProtocolVersion { .. } = e {
            return Self::Incompatible(e.to_string());
        }
        Self::Failed(describe(&e))
    }
}

impl From<anyhow::Error> for ConnectError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast_ref::<AuthError>() {
            Some(AuthError::AuthorizationRequired) => Self::Unauthorized { challenge: None },
            _ => Self::Failed(format!("{e:#}")),
        }
    }
}

struct Watcher {
    key: Option<String>,
    alive: Arc<Notify>,
}

struct Client {
    config: ClientConfig,
    events: mpsc::Sender<Event>,
    next_elicitation: Arc<AtomicU64>,
    waiting: Arc<Mutex<HashMap<u64, oneshot::Sender<ElicitResult>>>>,
    progress: Arc<Mutex<HashMap<ProgressToken, Watcher>>>,
    streams: Arc<Mutex<HashMap<RequestId, String>>>,
}

impl Client {
    async fn elicit(&self, params: Value, cancelled: CancellationToken) -> Result<ElicitResult, ErrorData> {
        let id = self.next_elicitation.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, reply);
        let _ = self.events.send(Event::Elicitation { id, params }).await;
        tokio::select! {
            answer = answer => answer.map_err(|_| ErrorData::internal_error("the client is closing", None)),
            () = cancelled.cancelled() => {
                self.waiting.lock().unwrap().remove(&id);
                let _ = self.events.send(Event::Withdrawn { id }).await;
                Err(ErrorData::internal_error("cancelled", None))
            }
        }
    }
}

fn to_json(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

impl Service<RoleClient> for Client {
    async fn handle_request(
        &self,
        request: ServerRequest,
        context: RequestContext<RoleClient>,
    ) -> Result<ClientResult, ErrorData> {
        match request {
            ServerRequest::PingRequest(_) => Ok(ClientResult::empty(())),
            ServerRequest::ElicitRequest(request) => {
                let answer = self.elicit(to_json(&request.params), context.ct).await?;
                Ok(ClientResult::ElicitResult(answer))
            }
            _ => Err(ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "not supported", None)),
        }
    }

    async fn handle_notification(
        &self,
        notification: ServerNotification,
        context: NotificationContext<RoleClient>,
    ) -> Result<(), ErrorData> {
        let event = if let ServerNotification::ProgressNotification(progress) = &notification {
            let key = {
                let watchers = self.progress.lock().unwrap();
                let watcher = watchers.get(&progress.params.progress_token);
                watcher
                    .inspect(|watcher| watcher.alive.notify_one())
                    .and_then(|watcher| watcher.key.clone())
            };
            let Some(key) = key else { return Ok(()) };
            Event::Progress {
                key,
                params: to_json(&progress.params),
            }
        } else {
            let mut message = to_json(&notification);
            let mut params = message["params"].take();
            // The SDK leaves the metadata here and `context.meta` empty.
            let meta = context.extensions.get::<NotificationMetaObject>();
            let stream = meta.and_then(NotificationMetaObject::subscription_id);
            let key = stream.and_then(|id| self.streams.lock().unwrap().get(&id).cloned());
            let meta = to_json(&meta);
            if params.is_null() {
                params = json!({});
            }
            if params.get("_meta").is_none() && meta.as_object().is_some_and(|meta| !meta.is_empty()) {
                params["_meta"] = meta;
            }
            Event::Notification {
                method: message["method"].as_str().unwrap_or_default().to_owned(),
                params,
                key,
            }
        };
        let _ = self.events.send(event).await;
        Ok(())
    }

    fn get_info(&self) -> ClientConfig {
        self.config.clone()
    }
}

/// Belongs on a current-thread runtime, where the tasks in which the SDK reports notifications run
/// in the order the server sent them.
pub struct Connection {
    peer: Peer<RoleClient>,
    server: Value,
    timeout: Duration,
    events: sync::Mutex<mpsc::Receiver<Event>>,
    next_elicitation: Arc<AtomicU64>,
    waiting: Arc<Mutex<HashMap<u64, oneshot::Sender<ElicitResult>>>>,
    progress: Arc<Mutex<HashMap<ProgressToken, Watcher>>>,
    streams: Arc<Mutex<HashMap<RequestId, String>>>,
    sign_in: Option<auth::SignInFollower>,
    stop: CancellationToken,
    stopped: watch::Receiver<bool>,
}

fn configured_version(config: &config::ServerConfig) -> Result<Option<ProtocolVersion>, ConnectError> {
    let Some(version) = &config.protocol_version else {
        return Ok(None);
    };
    let known = ProtocolVersion::KNOWN_VERSIONS;
    if let Some(version) = known.iter().find(|known| known.as_str() == version) {
        return Ok(Some(version.clone()));
    }
    let names: Vec<_> = known.iter().map(ProtocolVersion::as_str).collect();
    let names = names.join(", ");
    Err(ConnectError::Failed(format!(
        "protocol_version must be one of {names}"
    )))
}

fn lifecycle(version: Option<&ProtocolVersion>) -> ClientLifecycleMode {
    match version {
        None => ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(NEWEST_LEGACY),
        },
        Some(version) if version.has_initialize() => ClientLifecycleMode::Initialize,
        Some(version) => ClientLifecycleMode::Discover {
            preferred_versions: vec![version.clone()],
        },
    }
}

impl Connection {
    pub async fn open(
        name: &str,
        config: &config::ServerConfig,
        features: ClientFeatures,
        cwd: &Path,
        paths: &Paths,
    ) -> Result<Self, ConnectError> {
        let opening = Self::open_untimed(name, config, features, cwd, paths);
        time::timeout(config.timeout(), opening)
            .await
            .map_err(|_| ConnectError::Failed("it did not answer in time".into()))?
    }

    /// Servers from before `server/discover` may answer it with anything, or exit. The SDK only
    /// recognizes the ones that answer with a JSON-RPC error, so the others get a second connection
    /// that starts with `initialize`. So do the ones that stay silent when the timeout is too short
    /// for the SDK to notice; the first connection goes on meanwhile, as it may just be slow.
    async fn open_untimed(
        name: &str,
        config: &config::ServerConfig,
        features: ClientFeatures,
        cwd: &Path,
        paths: &Paths,
    ) -> Result<Self, ConnectError> {
        let version = configured_version(config)?;
        let open = |version| Self::open_with(name, config, features.clone(), cwd, paths, version);
        if version.is_some() {
            return open(version.as_ref()).await;
        }
        let mut probe = Box::pin(open(None));
        let patience = match config.timeout() / 2 {
            half if half < PROBE_TIMEOUT => half,
            _ => Duration::MAX,
        };
        let Ok(opened) = time::timeout(patience, &mut probe).await else {
            let legacy = Box::pin(open(Some(&NEWEST_LEGACY)));
            let (first, other) = future::select(probe, legacy).await.factor_first();
            return match first {
                Err(ConnectError::Failed(_)) => other.await,
                first => first,
            };
        };
        let Err(ConnectError::Failed(modern)) = opened else {
            return opened;
        };
        let opened = open(Some(&NEWEST_LEGACY)).await;
        opened.map_err(|e| match e {
            ConnectError::Failed(legacy) if legacy != modern => {
                ConnectError::Failed(format!("{modern}; with initialize: {legacy}"))
            }
            e => e,
        })
    }

    async fn open_with(
        name: &str,
        config: &config::ServerConfig,
        features: ClientFeatures,
        cwd: &Path,
        paths: &Paths,
        version: Option<&ProtocolVersion>,
    ) -> Result<Self, ConnectError> {
        let capabilities: ClientCapabilities =
            serde_json::from_value(features.capabilities).map_err(|e| ConnectError::Failed(e.to_string()))?;
        let mut client_config =
            ClientConfig::new(capabilities, Implementation::new(features.name, features.version));
        if let Some(version) = version {
            client_config = client_config.with_protocol_version(version.clone());
        }
        let (events, inbox) = mpsc::channel(EVENT_BUFFER);
        let client = Client {
            config: client_config,
            events: events.clone(),
            next_elicitation: Arc::new(AtomicU64::new(1)),
            waiting: Arc::default(),
            progress: Arc::default(),
            streams: Arc::default(),
        };
        let (waiting, progress) = (client.waiting.clone(), client.progress.clone());
        let next_elicitation = client.next_elicitation.clone();
        let streams = client.streams.clone();
        let mode = lifecycle(version);
        let stop = CancellationToken::new();
        let (service, sign_in) = match &config.endpoint {
            config::Endpoint::Stdio { .. } => {
                let transport = spawn(name, &config.endpoint, cwd)?;
                let service = serve_client_with_lifecycle_and_ct(client, transport, mode, stop.clone());
                (service.await?, None)
            }
            config::Endpoint::Http(server) => {
                let (transport, sign_in) = http_transport(paths, server).await?;
                let service = serve_client_with_lifecycle_and_ct(client, transport, mode, stop.clone());
                (service.await?, Some(sign_in))
            }
        };
        let peer = service.peer().clone();
        let server = peer.peer_info().map(|info| to_json(&*info)).unwrap_or_default();
        let (finished, stopped) = watch::channel(false);
        tokio::spawn(async move {
            let reason = match service.waiting().await {
                Ok(reason) => format!("{reason:?}"),
                Err(e) => e.to_string(),
            };
            let _ = finished.send(true);
            let _ = events.send(Event::Closed { reason }).await;
        });
        Ok(Self {
            peer,
            server,
            timeout: config.timeout(),
            events: sync::Mutex::new(inbox),
            next_elicitation,
            waiting,
            progress,
            streams,
            sign_in,
            stop,
            stopped,
        })
    }

    /// The negotiated version, the server's name, its capabilities and its instructions.
    pub fn server(&self) -> &Value {
        &self.server
    }

    /// `None` after the connection closed and everything before that was read.
    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }

    pub fn respond(&self, id: u64, result: Value) -> Result<(), String> {
        let result = serde_json::from_value(result).map_err(|e| e.to_string())?;
        if let Some(waiting) = self.waiting.lock().unwrap().remove(&id) {
            let _ = waiting.send(result);
            for watcher in self.progress.lock().unwrap().values() {
                watcher.alive.notify_one();
            }
        }
        Ok(())
    }

    /// Ends the connection the way the specification asks for and waits until it is done.
    pub async fn close(&self) {
        self.stop.cancel();
        self.waiting.lock().unwrap().clear();
        let _ = self.stopped.clone().wait_for(|stopped| *stopped).await;
    }

    pub async fn request(&self, request: Request) -> Result<Outcome, String> {
        if let Some(sign_in) = &self.sign_in {
            sign_in.follow().await.map_err(|e| format!("{e:#}"))?;
        }
        let result = match self.list(&request).await {
            Some(result) => result,
            None => self.send(request).await.map(|r| to_json(&r)),
        };
        match result {
            Ok(result) => Ok(Outcome::Result(result)),
            Err(ServiceError::McpError(error)) => Ok(Outcome::Error(to_json(&error))),
            Err(error) => match error.auth_challenge() {
                Some(challenge) => Ok(Outcome::Unauthorized(challenge.to_owned())),
                None if error.is_authorization_required() => Ok(Outcome::Unauthorized(String::new())),
                None => Err(describe(&error)),
            },
        }
    }

    /// Answers a list request from the SDK's cache when it can. `None` for other requests.
    async fn list(&self, request: &Request) -> Option<Result<Value, ServiceError>> {
        if request.fresh {
            return None;
        }
        let (peer, page) = (&self.peer, page(request));
        let listing: BoxFuture<_> = match &*request.method {
            "tools/list" => Box::pin(async { peer.list_tools(page).await.map(|r| to_json(&r)) }),
            "prompts/list" => Box::pin(async { peer.list_prompts(page).await.map(|r| to_json(&r)) }),
            "resources/list" => Box::pin(async { peer.list_resources(page).await.map(|r| to_json(&r)) }),
            "resources/templates/list" => {
                Box::pin(async { peer.list_resource_templates(page).await.map(|r| to_json(&r)) })
            }
            _ => return None,
        };
        let timeout = self.timeout;
        let listed = time::timeout(timeout, listing).await;
        Some(listed.unwrap_or(Err(ServiceError::Timeout { timeout })))
    }

    /// Waits without a limit while the server waits for the user, and starts over on progress.
    async fn send(&self, request: Request) -> Result<ServerResult, ServiceError> {
        let timeout = match request.timeout_ms {
            Some(0) => Duration::MAX,
            Some(ms) => Duration::from_millis(ms),
            None => self.timeout,
        };
        let Request {
            method,
            params,
            key,
            headers,
            ..
        } = request;
        let first_own_question = self.next_elicitation.load(Ordering::Relaxed);
        let options = PeerRequestOptions::no_options();
        let handle = self
            .peer
            .send_cancellable_request(encode(method, params, headers), options)
            .await?;
        if let Some(key) = &key {
            let mut streams = self.streams.lock().unwrap();
            streams.insert(handle.id.clone(), key.clone());
        }
        let alive = Arc::new(Notify::new());
        let watcher = Watcher {
            key,
            alive: alive.clone(),
        };
        self.progress
            .lock()
            .unwrap()
            .insert(handle.progress_token.clone(), watcher);
        let mut abandoned = Abandoned {
            connection: self,
            token: handle.progress_token.clone(),
            request: handle.id.clone(),
            answered: false,
        };
        let answer = handle.await_response();
        let longest = timeout.saturating_mul(MAX_PROGRESS_EXTENSIONS);
        let limit = time::sleep(longest);
        tokio::pin!(answer, limit);
        // The server does not say which request a question belongs to, but never to a later one.
        let may_ask_user = || {
            let waiting = self.waiting.lock().unwrap();
            waiting.keys().any(|question| *question >= first_own_question)
        };
        loop {
            tokio::select! {
                answer = &mut answer => {
                    abandoned.answered = true;
                    return answer;
                }
                () = alive.notified() => {}
                () = time::sleep(timeout) => {
                    if !may_ask_user() {
                        return Err(ServiceError::Timeout { timeout });
                    }
                }
                () = &mut limit => {
                    if !may_ask_user() {
                        return Err(ServiceError::Timeout { timeout });
                    }
                    limit.set(time::sleep(longest));
                }
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// The SDK does not report these causes as the `source` of its errors.
fn cause<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    if let Some(ClientInitializeError::TransportError { error, .. }) = error.downcast_ref() {
        return Some(error);
    }
    if let Some(StreamableHttpError::<reqwest::Error>::Client(error)) = error.downcast_ref() {
        return Some(error);
    }
    error.source()
}

fn describe(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = cause(error);
    while let Some(inner) = source {
        let cause_text = inner.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause(inner);
    }
    text
}

fn page(request: &Request) -> Option<PaginatedRequestParams> {
    let cursor = request.params["cursor"].as_str()?;
    Some(PaginatedRequestParams::default().with_cursor(Some(cursor.to_owned())))
}

/// The SDK's own type for methods it knows, so that it can add what the transport needs.
/// `subscriptions/listen` stays generic because the SDK drops the filters of extensions.
fn encode(method: String, params: Value, headers: BTreeMap<String, String>) -> ClientRequest {
    if method != "subscriptions/listen" && headers.is_empty() {
        let request = serde_json::from_value(json!({"method": method, "params": params}));
        if let Ok(request) = request {
            return request;
        }
    }
    let params = if params.is_null() { json!({}) } else { params };
    let mut request = CustomRequest::new(method, Some(params));
    request.extensions.insert(http::RoutingHeaders(headers));
    ClientRequest::CustomRequest(request)
}

/// Tells the server when the caller stops waiting for an answer.
struct Abandoned<'a> {
    connection: &'a Connection,
    token: ProgressToken,
    request: RequestId,
    answered: bool,
}

impl Drop for Abandoned<'_> {
    fn drop(&mut self) {
        self.connection.progress.lock().unwrap().remove(&self.token);
        self.connection.streams.lock().unwrap().remove(&self.request);
        if self.answered {
            return;
        }
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let id = self.request.clone();
        let peer = self.connection.peer.clone();
        runtime.spawn(async move {
            let cancelled = json!({
                "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": "the user cancelled the request"},
            });
            if let Ok(cancelled) = serde_json::from_value(cancelled) {
                let _ = peer.send_notification(cancelled).await;
            }
        });
    }
}

fn spawn(name: &str, endpoint: &config::Endpoint, cwd: &Path) -> Result<TokioChildProcess, ConnectError> {
    let config::Endpoint::Stdio {
        command,
        args,
        env,
        cwd: dir,
    } = endpoint
    else {
        unreachable!("the caller matched a stdio server")
    };
    let mut process = Command::new(command);
    process.args(args).envs(env).current_dir(match dir {
        Some(dir) => cwd.join(dir),
        None => cwd.to_owned(),
    });
    let (transport, stderr) = TokioChildProcess::builder(process)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ConnectError::Failed(format!("cannot start {command}: {e}")))?;
    if let Some(stderr) = stderr {
        let name = name.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(server = name, "{line}");
            }
        });
    }
    Ok(transport)
}

type HttpTransport = StreamableHttpClientTransport<AuthClient<http::RoutedClient>>;

async fn http_transport(
    paths: &Paths,
    server: &config::HttpEndpoint,
) -> Result<(HttpTransport, auth::SignInFollower), ConnectError> {
    let mut headers = HashMap::new();
    for (name, value) in &server.headers {
        if http::is_sent_anyway(name, value).map_err(ConnectError::Failed)? {
            continue;
        }
        let (Ok(name), Ok(value)) = (name.parse(), value.parse()) else {
            return Err(ConnectError::Failed(format!("the header {name} is not valid")));
        };
        headers.insert(name, value);
    }
    let mut config = StreamableHttpClientTransportConfig::with_uri(server.url.as_str())
        .custom_headers(headers)
        .reinit_on_expired_session(true);
    let credentials = auth::credentials(paths, server).await?;
    if let Some(token) = credentials.token {
        config = config.auth_header(token);
    }
    let client = http::client().map_err(|e| ConnectError::Failed(e.to_string()))?;
    let client = AuthClient::new(http::RoutedClient(client), credentials.manager);
    let sign_in =
        auth::SignInFollower::new(paths, server, client.auth_manager.clone(), credentials.client_id);
    Ok((
        StreamableHttpClientTransport::with_client(client, config),
        sign_in,
    ))
}

#[cfg(test)]
mod tests {
    use super::{ClientFeatures, Connection, EVENT_BUFFER, Event, Outcome, Request};
    use rholet_store::Paths;
    use serde_json::json;
    use std::{path::Path, time::Duration};
    use tokio::time;

    /// Starts a server that runs `when_ready` after the greeting and `on_line` for what follows.
    async fn connect(when_ready: &str, on_line: &str) -> Connection {
        let script = format!(
            r#"
say() {{ printf '%s\n' "$1"; }}
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) say '{{"jsonrpc":"2.0","id":'$id',"result":{{"protocolVersion":"2025-06-18","capabilities":{{}},"serverInfo":{{"name":"a","version":"1"}}}}}}' ;;
    *'notifications/initialized'*) {when_ready} ;;
    {on_line}
  esac
done"#
        );
        let config = json!({"command": "sh", "args": ["-c", script], "protocol_version": "2025-06-18"});
        let features = ClientFeatures {
            name: "test".into(),
            version: "1".into(),
            capabilities: json!({"elicitation": {}}),
        };
        let nowhere = Paths {
            config_dir: "/nowhere".into(),
            data_dir: "/nowhere".into(),
            state_dir: "/nowhere".into(),
            runtime_dir: "/nowhere".into(),
        };
        let config = serde_json::from_value(config).unwrap();
        let opened = Connection::open("a", &config, features, Path::new("/"), &nowhere).await;
        opened.unwrap_or_else(|e| panic!("{e}"))
    }

    const ASK_USER: &str = r#"say '{"jsonrpc":"2.0","id":"form","method":"elicitation/create","params":{"message":"Name?","requestedSchema":{"type":"object","properties":{}}}}'"#;

    async fn asked_user(connection: &Connection) -> u64 {
        match connection.next_event().await {
            Some(Event::Elicitation { id, .. }) => id,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn request(method: &str) -> Request {
        let request = json!({"method": method, "params": {"name": "a", "uri": "a:b"}, "timeout_ms": 2000});
        serde_json::from_value(request).unwrap()
    }

    #[tokio::test]
    async fn only_a_request_that_can_have_asked_the_user_waits_for_the_answer() {
        let connection = connect("", &format!(r#"*'"tools/call"'*) {ASK_USER} ;;"#)).await;
        let asking = connection.request(request("tools/call"));
        tokio::pin!(asking);
        tokio::select! {
            outcome = &mut asking => panic!("{outcome:?}"),
            _ = asked_user(&connection) => {}
        }

        time::pause();
        let unrelated = tokio::select! {
            outcome = &mut asking => panic!("{outcome:?}"),
            outcome = connection.request(request("resources/read")) => outcome,
            () = time::sleep(Duration::from_secs(1000)) => panic!("the other request never ends"),
        };
        assert!(unrelated.is_err(), "{unrelated:?}");
        let waiting = time::timeout(Duration::from_secs(1000), asking).await;
        assert!(waiting.is_err(), "{waiting:?}");
    }

    #[tokio::test]
    async fn a_request_gets_its_whole_timeout_again_after_the_user_answered() {
        let on_line = format!(
            r#"
    *'"tools/call"'*) call=$id; {ASK_USER} ;;
    *'"action"'*) sleep 1; say '{{"jsonrpc":"2.0","id":'$call',"result":{{"content":[]}}}}' ;;"#
        );
        let connection = connect("", &on_line).await;
        let answer = async {
            let id = asked_user(&connection).await;
            time::sleep(Duration::from_millis(1500)).await;
            connection.respond(id, json!({"action": "decline"})).unwrap();
        };
        let (outcome, ()) = tokio::join!(connection.request(request("tools/call")), answer);
        assert!(matches!(outcome, Ok(Outcome::Result(_))), "{outcome:?}");
    }

    #[tokio::test]
    async fn a_connection_closes_although_nobody_reads_its_events() {
        let flood = r#"i=0; while [ $i -lt 1100 ]; do say '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'; i=$((i+1)); done"#;
        let connection = connect(flood, "").await;
        while connection.events.lock().await.len() < EVENT_BUFFER {
            time::sleep(Duration::from_millis(5)).await;
        }
        let closed = time::timeout(Duration::from_secs(10), connection.close()).await;
        assert!(closed.is_ok());
    }
}
