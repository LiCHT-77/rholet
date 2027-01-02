//! The browser page that shows MCP Apps. Apps come from servers nobody vouches for, so they run in
//! frames of a second origin, under a Content-Security-Policy that this server sends as a header.

use anyhow::{Context, Result};
use aws_lc_rs::{constant_time, rand};
use futures_util::{Stream, StreamExt, stream};
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY},
    server::conn::http1::Builder,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{self, mpsc},
    task::{AbortHandle, JoinSet},
};

const HOST_PAGE: &str = include_str!("apps/host.html");
const SANDBOX_PAGE: &str = include_str!("apps/sandbox.html");
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const EVENT_BUFFER: usize = 256;

type Reply = Response<BoxBody<Bytes, Infallible>>;

/// The origins an app says it needs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppCsp {
    pub connect_domains: Vec<String>,
    pub resource_domains: Vec<String>,
    pub frame_domains: Vec<String>,
    pub base_uri_domains: Vec<String>,
}

/// A source is only taken when it names a host, so that it can neither end the directive it is
/// put into nor open the policy with a keyword or a bare scheme.
fn is_origin(source: &str) -> bool {
    let Some((scheme, rest)) = source.split_once("://") else {
        return false;
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = authority.split_once(':').unwrap_or((authority, "*"));
    let host = host.strip_prefix("*.").unwrap_or(host);
    let label = |label: &str| {
        !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    ["http", "https", "ws", "wss"].contains(&scheme)
        && host.split('.').all(label)
        && (port == "*" || port.parse::<u16>().is_ok())
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.~/%".contains(c))
}

impl AppCsp {
    /// Drops what is not an origin and returns it.
    pub fn sanitize(&mut self) -> Vec<String> {
        let lists = [
            &mut self.connect_domains,
            &mut self.resource_domains,
            &mut self.frame_domains,
            &mut self.base_uri_domains,
        ];
        let mut refused = Vec::new();
        for list in lists {
            refused.extend(list.extract_if(.., |source| !is_origin(source)));
        }
        refused
    }

    fn header(&self, host: &str) -> String {
        let or = |list: &[String], default: &str| match list {
            [] => default.to_owned(),
            _ => list.join(" "),
        };
        let connect = or(&self.connect_domains, "'none'");
        let resources = self.resource_domains.join(" ");
        let frames = or(&self.frame_domains, "'none'");
        let bases = or(&self.base_uri_domains, "'self'");
        format!(
            "default-src 'none'; script-src 'self' 'unsafe-inline' {resources}; \
             style-src 'self' 'unsafe-inline' {resources}; connect-src {connect}; \
             img-src 'self' data: {resources}; font-src 'self' {resources}; \
             media-src 'self' data: {resources}; frame-src {frames}; object-src 'none'; \
             base-uri {bases}; form-action 'none'; frame-ancestors {host}"
        )
    }
}

/// What the page did.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEvent {
    /// A page connected and shows nothing yet. It replaces the one before.
    Opened,
    Closed,
    Message {
        message: Value,
    },
}

struct Page {
    id: u64,
    sender: mpsc::UnboundedSender<Value>,
}

struct Shared {
    /// Keeps other local programs and web pages out.
    token: String,
    host: String,
    sandbox: String,
    policies: Mutex<HashMap<String, String>>,
    page: Mutex<Option<Page>>,
    next_page: AtomicU64,
    events: mpsc::Sender<AppEvent>,
}

pub struct AppHost {
    shared: Arc<Shared>,
    inbox: sync::Mutex<mpsc::Receiver<AppEvent>>,
    servers: [AbortHandle; 2],
}

impl Drop for AppHost {
    fn drop(&mut self) {
        self.servers.iter().for_each(AbortHandle::abort);
    }
}

fn secret() -> Result<String> {
    let mut bytes = [0; 24];
    rand::fill(&mut bytes)
        .ok()
        .context("there are no random numbers")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn reply(status: StatusCode, kind: &str, body: impl Into<Bytes>) -> Reply {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, kind)
        .header(CACHE_CONTROL, "no-store")
        .header(REFERRER_POLICY, "no-referrer")
        .header("x-content-type-options", "nosniff")
        .body(Full::new(body.into()).boxed())
        .expect("the headers are valid")
}

fn refuse(status: StatusCode) -> Reply {
    reply(status, "text/plain; charset=utf-8", status.to_string())
}

fn page(html: String, policy: &str) -> Reply {
    let mut page = reply(StatusCode::OK, "text/html; charset=utf-8", html);
    match policy.parse() {
        Ok(policy) => page.headers_mut().insert(CONTENT_SECURITY_POLICY, policy),
        Err(_) => return refuse(StatusCode::INTERNAL_SERVER_ERROR),
    };
    page
}

/// Reports the page as closed when the browser hangs up.
struct Leaving(Arc<Shared>, u64);

impl Drop for Leaving {
    fn drop(&mut self) {
        let mut page = self.0.page.lock().unwrap();
        if page.as_ref().is_some_and(|page| page.id == self.1) {
            *page = None;
            let _ = self.0.events.try_send(AppEvent::Closed);
        }
    }
}

impl Shared {
    async fn answer_host(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let path = request.uri().path().strip_prefix('/').unwrap_or_default();
        let Some((token, path)) = path.split_once('/') else {
            return refuse(StatusCode::NOT_FOUND);
        };
        if constant_time::verify_slices_are_equal(token.as_bytes(), self.token.as_bytes()).is_err() {
            return refuse(StatusCode::NOT_FOUND);
        }
        match (request.method(), path) {
            (&Method::GET, "") => self.host_page(),
            (&Method::GET, "events") => self.open_page().await,
            (&Method::POST, "messages") => self.take_message(request).await,
            _ => refuse(StatusCode::NOT_FOUND),
        }
    }

    fn host_page(&self) -> Reply {
        let Ok(nonce) = secret() else {
            return refuse(StatusCode::INTERNAL_SERVER_ERROR);
        };
        let html = HOST_PAGE
            .replace("{{nonce}}", &nonce)
            .replace("{{sandbox}}", &self.sandbox);
        let policy = format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
             connect-src 'self'; frame-src {}; frame-ancestors 'none'; base-uri 'none'; \
             form-action 'none'",
            self.sandbox
        );
        page(html, &policy)
    }

    async fn open_page(self: Arc<Self>) -> Reply {
        let (sender, messages) = mpsc::unbounded_channel();
        let id = self.next_page.fetch_add(1, Ordering::Relaxed);
        if let Some(old) = self.page.lock().unwrap().replace(Page { id, sender }) {
            let _ = old.sender.send(json!({"type": "replaced"}));
        }
        let leaving = Leaving(self.clone(), id);
        let _ = self.events.send(AppEvent::Opened).await;
        let body = stream::once(async { ":\n\n".to_owned() }).chain(lines(messages, leaving));
        let body = StreamBody::new(body.map(|line| Ok(Frame::data(Bytes::from(line)))));
        let mut reply = reply(StatusCode::OK, "text/event-stream", "");
        *reply.body_mut() = BodyExt::boxed(body);
        reply
    }

    async fn take_message(&self, request: Request<Incoming>) -> Reply {
        let header = |name| request.headers().get(name).and_then(|value| value.to_str().ok());
        if header(ORIGIN) != Some(&self.host) || header(CONTENT_TYPE) != Some("application/json") {
            return refuse(StatusCode::FORBIDDEN);
        }
        let Ok(body) = Limited::new(request.into_body(), MAX_MESSAGE).collect().await else {
            return refuse(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let Ok(message) = serde_json::from_slice(&body.to_bytes()) else {
            return refuse(StatusCode::BAD_REQUEST);
        };
        let _ = self.events.send(AppEvent::Message { message }).await;
        reply(StatusCode::NO_CONTENT, "text/plain", "")
    }

    async fn answer_sandbox(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let view = request.uri().path().trim_start_matches('/');
        let policy = self.policies.lock().unwrap().get(view).cloned();
        match policy {
            Some(policy) if request.method() == Method::GET => {
                page(SANDBOX_PAGE.replace("{{host}}", &self.host), &policy)
            }
            _ => refuse(StatusCode::NOT_FOUND),
        }
    }
}

fn lines(messages: mpsc::UnboundedReceiver<Value>, leaving: Leaving) -> impl Stream<Item = String> {
    stream::unfold((messages, leaving), |(mut messages, leaving)| async {
        let message = messages.recv().await?;
        Some((format!("data: {message}\n\n"), (messages, leaving)))
    })
}

fn serve<F, A>(listener: TcpListener, origin: String, answer: F) -> AbortHandle
where
    F: Fn(Request<Incoming>) -> A + Clone + Send + 'static,
    A: Future<Output = Reply> + Send + 'static,
{
    let serving = tokio::spawn(async move {
        let mut open = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            while open.try_join_next().is_some() {}
            let (answer, origin) = (answer.clone(), origin.clone());
            let service = service_fn(move |request: Request<Incoming>| {
                // A web page that points its own name at this address sends that name.
                let host = request.headers().get(HOST).and_then(|host| host.to_str().ok());
                let here = host.is_some() && host == origin.strip_prefix("http://");
                let answer = here.then(|| answer(request));
                async move {
                    Ok::<_, Infallible>(match answer {
                        Some(answer) => answer.await,
                        None => refuse(StatusCode::MISDIRECTED_REQUEST),
                    })
                }
            });
            open.spawn(async move {
                let http = Builder::new();
                let _ = http.serve_connection(TokioIo::new(stream), service).await;
            });
        }
    });
    serving.abort_handle()
}

async fn listen() -> Result<(TcpListener, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await;
    let listener = listener.context("cannot serve the page of the apps")?;
    let origin = format!("http://{}", listener.local_addr()?);
    Ok((listener, origin))
}

impl AppHost {
    pub async fn start() -> Result<Self> {
        let (host_listener, host) = listen().await?;
        let (sandbox_listener, sandbox) = listen().await?;
        let (events, inbox) = mpsc::channel(EVENT_BUFFER);
        let shared = Arc::new(Shared {
            token: secret()?,
            host: host.clone(),
            sandbox: sandbox.clone(),
            policies: Mutex::default(),
            page: Mutex::default(),
            next_page: AtomicU64::new(1),
            events,
        });
        let (for_host, for_sandbox) = (shared.clone(), shared.clone());
        let servers = [
            serve(host_listener, host, move |request| {
                for_host.clone().answer_host(request)
            }),
            serve(sandbox_listener, sandbox, move |request| {
                for_sandbox.clone().answer_sandbox(request)
            }),
        ];
        Ok(Self {
            shared,
            inbox: sync::Mutex::new(inbox),
            servers,
        })
    }

    pub fn url(&self) -> String {
        format!("{}/{}/", self.shared.host, self.shared.token)
    }

    /// The address of a sandbox that holds an app to this policy.
    pub fn sandbox(&self, csp: &AppCsp) -> Result<String> {
        let view = secret()?;
        let policy = csp.header(&self.shared.host);
        self.shared.policies.lock().unwrap().insert(view.clone(), policy);
        Ok(format!("{}/{view}", self.shared.sandbox))
    }

    /// Takes the address of a sandbox back.
    pub fn close_sandbox(&self, url: &str) {
        let view = url.rsplit('/').next().unwrap_or_default();
        self.shared.policies.lock().unwrap().remove(view);
    }

    /// Hands a message to the page. `false` means that no page is open.
    pub fn send(&self, message: Value) -> bool {
        let page = self.shared.page.lock().unwrap();
        page.as_ref()
            .is_some_and(|page| page.sender.send(message).is_ok())
    }

    pub async fn next_event(&self) -> Option<AppEvent> {
        self.inbox.lock().await.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::{AppCsp, AppEvent, AppHost};
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::{io::AsyncWriteExt, net::TcpStream, time};

    #[test]
    fn only_origins_reach_the_policy() {
        let good = [
            "https://api.example.com",
            "wss://*.example.com:8443",
            "http://localhost:3000",
            "https://cdn.example.com/npm/",
        ];
        let bad = [
            "*",
            "https:",
            "https://*",
            "data:",
            "'unsafe-eval'",
            "cdn.example.com",
            "https://a.com; script-src *",
            "https://a.com https://b.com",
            "https://a.com,https://b.com",
            "https://user@a.com",
            "https://a.com:99999",
            "https://a.com/\r\nx: y",
        ];
        let mut csp = AppCsp {
            connect_domains: good.iter().chain(&bad).map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(csp.sanitize(), bad);
        assert_eq!(csp.connect_domains, good);
    }

    /// A browser tab that connects and then reads nothing.
    async fn open_tab(host: &AppHost) -> TcpStream {
        let address = host.shared.host.strip_prefix("http://").unwrap();
        let mut tab = TcpStream::connect(address).await.unwrap();
        let token = &host.shared.token;
        let request = format!("GET /{token}/events HTTP/1.1\r\nhost: {address}\r\n\r\n");
        tab.write_all(request.as_bytes()).await.unwrap();
        assert!(matches!(host.next_event().await, Some(AppEvent::Opened)));
        tab
    }

    #[tokio::test]
    async fn an_old_tab_that_hangs_up_late_leaves_the_current_one_open() {
        let host = AppHost::start().await.unwrap();
        let without_tabs = Arc::strong_count(&host.shared);
        let stuck = open_tab(&host).await;
        let with_one_tab = Arc::strong_count(&host.shared);
        assert!(host.send(json!("x".repeat(32 * 1024 * 1024))));
        drop(open_tab(&host).await);
        assert!(matches!(host.next_event().await, Some(AppEvent::Closed)));
        let _current = open_tab(&host).await;
        assert!(Arc::strong_count(&host.shared) > with_one_tab);

        drop(stuck);
        while Arc::strong_count(&host.shared) > with_one_tab {
            time::sleep(Duration::from_millis(5)).await;
        }
        assert!(with_one_tab > without_tabs);
        assert!(host.send(json!("still there")));
    }

    #[test]
    fn an_app_that_declares_nothing_reaches_nothing() {
        let header = AppCsp::default().header("http://127.0.0.1:1");
        for directive in [
            "default-src 'none'",
            "script-src 'self' 'unsafe-inline' ",
            "connect-src 'none'",
            "img-src 'self' data: ",
            "frame-src 'none'",
            "object-src 'none'",
            "base-uri 'self'",
        ] {
            assert!(
                header.split("; ").any(|part| part == directive),
                "{directive}: {header}"
            );
        }
    }
}
