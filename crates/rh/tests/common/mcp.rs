//! An MCP server over HTTP whose answers a test scripts.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{broadcast, watch},
    time,
};

pub const MODERN: &str = "2026-07-28";

/// One HTTP request.
#[derive(Clone, Debug)]
pub struct Ask {
    /// With the query.
    pub path: String,
    pub headers: HashMap<String, String>,
    pub text: String,
    /// Null when the request is not JSON.
    pub body: Value,
}

impl Ask {
    pub fn rpc(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }

    pub fn params(&self) -> &Value {
        &self.body["params"]
    }

    pub fn arguments(&self) -> &Value {
        &self.body["params"]["arguments"]
    }
}

pub enum Answer {
    Result(Value),
    Error(Value),
    Http {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: String,
    },
    /// Sends what [`Stub::notify`] gets until the client hangs up.
    Stream,
    /// Leaves the client waiting.
    Silence,
}

impl From<Value> for Answer {
    fn from(result: Value) -> Self {
        Self::Result(result)
    }
}

pub fn text(text: impl Into<String>) -> Answer {
    json!({"content": [{"type": "text", "text": text.into()}]}).into()
}

pub fn tool(name: &str) -> Value {
    json!({"name": name, "inputSchema": {"type": "object"}})
}

pub fn not_found() -> Answer {
    Answer::Error(json!({"code": -32601, "message": "not found"}))
}

pub fn page(body: Value) -> Answer {
    Answer::Http {
        status: "200 OK",
        headers: vec![("content-type", "application/json".into())],
        body: body.to_string(),
    }
}

pub struct Stub {
    pub url: String,
    log: Arc<Mutex<Vec<Ask>>>,
    stream: broadcast::Sender<Value>,
    stop: watch::Sender<bool>,
}

async fn read(stream: &mut TcpStream) -> Option<Ask> {
    let mut data = Vec::new();
    let end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if stream.read_buf(&mut data).await.ok()? == 0 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = head.lines();
    let path = lines.next()?.split(' ').nth(1)?.to_owned();
    let headers: HashMap<_, _> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_lowercase(), value.to_owned()))
        .collect();
    let length = headers.get("content-length").map_or(0, |l| l.parse().unwrap());
    while data.len() < end + 4 + length {
        if stream.read_buf(&mut data).await.ok()? == 0 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&data[end + 4..]).into_owned();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Some(Ask {
        path,
        headers,
        text,
        body,
    })
}

fn response(status: &str, headers: &[(&str, String)], body: &str) -> String {
    let headers: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    format!("HTTP/1.1 {status}\r\n{headers}connection: close\r\n\r\n{body}")
}

async fn stream_events(mut stream: TcpStream, ask: &Ask, mut events: broadcast::Receiver<Value>) {
    let id = &ask.body["id"];
    let head = response("200 OK", &[("content-type", "text/event-stream".into())], "");
    let first = match ask.rpc() {
        "events/stream" => json!({
            "method": "notifications/events/active",
            "params": {"cursor": ask.params()["cursor"], "heartbeatMs": 30_000},
        }),
        _ => json!({
            "method": "notifications/subscriptions/acknowledged",
            "params": {"notifications": ask.params()["notifications"]},
        }),
    };
    let mut next = Some(first);
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    while let Some(mut message) = next {
        message["jsonrpc"] = "2.0".into();
        if message.get("result").is_none() {
            message["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] = id.clone();
        }
        let line = format!("data: {message}\n\n");
        if stream.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        let mut hung_up = [0];
        next = tokio::select! {
            event = events.recv() => event.ok(),
            _ = stream.read(&mut hung_up) => None,
        };
    }
}

impl Stub {
    /// `answer` gets every request, also those that are not for the MCP endpoint `/mcp`.
    pub async fn start(answer: impl Fn(&Ask) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (sender, _) = broadcast::channel(64);
        let (stop, mut stopped) = watch::channel(false);
        let stub = Self {
            url,
            log: log.clone(),
            stream: sender.clone(),
            stop,
        };
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = stopped.changed() => break,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let (log, answer, sender) = (log.clone(), answer.clone(), sender.clone());
                tokio::spawn(async move {
                    let Some(ask) = read(&mut stream).await else {
                        return;
                    };
                    let events = sender.subscribe();
                    log.lock().unwrap().push(ask.clone());
                    let id = &ask.body["id"];
                    let json = [("content-type", "application/json".to_owned())];
                    let reply = match answer(&ask) {
                        Answer::Stream => {
                            return stream_events(stream, &ask, events).await;
                        }
                        Answer::Silence => {
                            let _ = stream.read(&mut [0]).await;
                            return;
                        }
                        Answer::Http {
                            status,
                            headers,
                            body,
                        } => response(status, &headers, &body),
                        _ if ask.path.starts_with("/mcp") && id.is_null() => {
                            response("202 Accepted", &[], "")
                        }
                        Answer::Result(result) => {
                            let body = json!({"jsonrpc": "2.0", "id": id, "result": result});
                            response("200 OK", &json, &body.to_string())
                        }
                        Answer::Error(error) => {
                            let body = json!({"jsonrpc": "2.0", "id": id, "error": error});
                            response("200 OK", &json, &body.to_string())
                        }
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        stub
    }

    /// A server of the 2026-07-28 revision. `answer` gets what is not `server/discover`.
    pub async fn modern(
        capabilities: Value,
        answer: impl Fn(&Ask) -> Answer + Send + Sync + 'static,
    ) -> Self {
        Self::start(move |ask| {
            let answer = match ask.rpc() {
                "server/discover" => json!({
                    "supportedVersions": [MODERN],
                    "capabilities": capabilities,
                    "instructions": "Be kind to the stub.",
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "stub", "version": "1"}},
                })
                .into(),
                _ => answer(ask),
            };
            let Answer::Result(mut result) = answer else {
                return answer;
            };
            let defaults = json!({"resultType": "complete", "ttlMs": 0, "cacheScope": "private"});
            for (key, value) in defaults.as_object().unwrap() {
                if result.get(key).is_none() {
                    result[key] = value.clone();
                }
            }
            Answer::Result(result)
        })
        .await
    }

    /// Stops accepting connections, as when the server process exits.
    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }

    /// Sends a message on every open [`Answer::Stream`].
    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.stream.send(json!({"method": method, "params": params}));
    }

    pub fn asked(&self, method: &str) -> Vec<Ask> {
        let log = self.log.lock().unwrap();
        log.iter().filter(|ask| ask.rpc() == method).cloned().collect()
    }

    /// Requests to a path outside the MCP endpoint.
    pub fn fetched(&self, path: &str) -> Vec<Ask> {
        let log = self.log.lock().unwrap();
        log.iter()
            .filter(|ask| ask.path.split('?').next() == Some(path))
            .cloned()
            .collect()
    }

    /// The last request with this method, once there are at least `count` of them.
    pub async fn wait_for(&self, method: &str, count: usize) -> Ask {
        for _ in 0..1000 {
            let asked = self.asked(method);
            if asked.len() >= count {
                return asked.last().unwrap().clone();
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{method} was asked {} times", self.asked(method).len());
    }
}
