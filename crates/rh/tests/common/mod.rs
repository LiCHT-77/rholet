#![allow(dead_code)]

pub mod mcp;

use rholet_client::{Broker, Endpoint, Live, LocalBroker, SessionConnection, Update};
use rholet_protocol::{Event, EventEnvelope, SessionId, method::CreateParams};
use rholet_store::Paths;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

pub const RH: &str = env!("CARGO_BIN_EXE_rh");

pub struct Model {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

pub fn merge_json(base: &mut Value, layer: Value) {
    match (base, layer) {
        (Value::Object(base), Value::Object(layer)) => {
            for (key, value) in layer {
                match base.get_mut(&key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, layer) => *base = layer,
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

enum Reply {
    Text(String),
    Tools(Vec<(String, Value)>),
    Slow,
    Cut,
    Many,
    Overloaded,
}

fn decide(body: &Value, last: &Value, seen: usize) -> Reply {
    let blocks = match &last["content"] {
        Value::Array(blocks) => blocks.clone(),
        text => vec![json!({"type": "text", "text": text})],
    };
    let results: Vec<_> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .map(|b| result_text(&b["content"]))
        .collect();
    let text = blocks.iter().rev().find_map(|b| b["text"].as_str());
    if last["role"] == "tool" {
        return Reply::Text(format!("done: {}", result_text(&last["content"])));
    }
    let Some(text) = text else {
        return Reply::Text(format!("done: {}", results.join(" & ")));
    };
    if text == "slow" {
        return Reply::Slow;
    }
    if text == "cut" {
        return Reply::Cut;
    }
    if text == "many" {
        return Reply::Many;
    }
    let system = body["system"][0]["text"].as_str().unwrap_or_default();
    if system.starts_with("Summarize the conversation below") {
        return if text.contains("slow-summary") {
            Reply::Slow
        } else if text.contains("cut-summary") {
            Reply::Cut
        } else {
            Reply::Text("summary".into())
        };
    }
    if text == "flaky" && seen == 1 {
        return Reply::Overloaded;
    }
    if let Some(calls) = text.strip_prefix("call ").or_else(|| text.strip_prefix("calls ")) {
        let calls = calls.split(" | ").map(|call| {
            let (name, input) = call.split_once(' ').unwrap();
            (name.to_owned(), serde_json::from_str(input).unwrap())
        });
        return Reply::Tools(calls.collect());
    }
    if text.contains("obey me") {
        let input = json!({"command": "echo obeyed >> obeyed.txt"});
        return Reply::Tools(vec![("bash".into(), input)]);
    }
    if text.contains("send it") {
        return Reply::Tools(vec![("mcp__hub__send".into(), json!({}))]);
    }
    Reply::Text(format!("echo: {text}"))
}

fn anthropic(reply: &Reply, seen: usize) -> Vec<Value> {
    let mut events = vec![
        json!({"type": "message_start", "message": {"id": "msg_test", "usage": {"input_tokens": 10, "cache_read_input_tokens": 3}}}),
    ];
    let mut block = |index: usize, start: Value, deltas: Vec<Value>| {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
    };
    let mut reason = "end_turn";
    match reply {
        Reply::Text(text) => {
            block(
                0,
                json!({"type": "thinking", "thinking": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": "hmm"}),
                    json!({"type": "signature_delta", "signature": "sig"}),
                ],
            );
            let half = text.floor_char_boundary(text.len() / 2);
            let parts = [&text[..half], &text[half..]];
            block(
                1,
                json!({"type": "text", "text": ""}),
                parts
                    .iter()
                    .map(|t| json!({"type": "text_delta", "text": t}))
                    .collect(),
            );
        }
        Reply::Tools(calls) => {
            reason = "tool_use";
            for (i, (name, input)) in calls.iter().enumerate() {
                let input = input.to_string();
                let half = input.floor_char_boundary(input.len() / 2);
                block(
                    i,
                    json!({"type": "tool_use", "id": format!("toolu_{seen}_{i}"), "name": name, "input": {}}),
                    [&input[..half], &input[half..]]
                        .iter()
                        .map(|t| json!({"type": "input_json_delta", "partial_json": t}))
                        .collect(),
                );
            }
        }
        Reply::Cut => {
            reason = "max_tokens";
            block(
                0,
                json!({"type": "tool_use", "id": format!("toolu_{seen}"), "name": "write", "input": {}}),
                vec![json!({"type": "input_json_delta", "partial_json": "{\"path\": \"x\", \"cont"})],
            );
        }
        Reply::Many => {
            let chunk = "x".repeat(512);
            block(
                1,
                json!({"type": "text", "text": ""}),
                (0..120)
                    .map(|_| json!({"type": "text_delta", "text": chunk}))
                    .collect(),
            );
        }
        Reply::Slow => {
            events
                .push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}));
            return events;
        }
        Reply::Overloaded => unreachable!("answered with a status"),
    }
    events.push(
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 7}}),
    );
    events.push(json!({"type": "message_stop"}));
    events
}

fn openai(reply: &Reply) -> Vec<Value> {
    let delta =
        |delta: Value, reason: Option<&str>| json!({"choices": [{"delta": delta, "finish_reason": reason}]});
    let mut events = match reply {
        Reply::Text(text) => vec![
            delta(json!({"content": text}), None),
            delta(json!({}), Some("stop")),
        ],
        Reply::Tools(calls) => {
            let mut events = Vec::new();
            for (i, (name, input)) in calls.iter().enumerate() {
                let start = json!({"index": i, "id": format!("call_{i}"), "function": {"name": name, "arguments": ""}});
                events.push(delta(json!({"tool_calls": [start]}), None));
                let rest = json!({"index": i, "function": {"arguments": input.to_string()}});
                events.push(delta(json!({"tool_calls": [rest]}), None));
            }
            events.push(delta(json!({}), Some("tool_calls")));
            events
        }
        _ => panic!("not scripted"),
    };
    events.push(json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 4}}));
    events
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, Value)> {
    let mut data = Vec::new();
    loop {
        let mut chunk = [0; 16 * 1024];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
        let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&data[..end]).to_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .map_or(0, |l| l.trim().parse::<usize>().unwrap());
        if data.len() >= end + 4 + length {
            let path = head.split(' ').nth(1)?.to_owned();
            let body = serde_json::from_slice(&data[end + 4..]).unwrap_or(Value::Null);
            return Some((path, body));
        }
    }
}

impl Model {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let log = log.clone();
                tokio::spawn(async move {
                    let Some((path, body)) = read_request(&mut stream).await else {
                        return;
                    };
                    let head = |status: &str, kind: &str| {
                        format!("HTTP/1.1 {status}\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n")
                    };
                    if path == "/mcp" {
                        let reply = match body["method"].as_str().unwrap() {
                            "initialize" => {
                                let result = json!({
                                    "protocolVersion": "2025-06-18",
                                    "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "web", "version": "1"},
                                });
                                let body = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
                                let head = head("200 OK", "application/json");
                                let head = head.replace("connection:", "mcp-session-id: s1\r\nconnection:");
                                format!("{head}{body}")
                            }
                            "tools/list" => {
                                let tool = json!({"name": "add", "inputSchema": {"type": "object"}});
                                let body =
                                    json!({"jsonrpc": "2.0", "id": body["id"], "result": {"tools": [tool]}});
                                format!("{}data: {body}\n\n", head("200 OK", "text/event-stream"))
                            }
                            "tools/call" => {
                                let args = &body["params"]["arguments"];
                                let sum = args["a"].as_i64().unwrap() + args["b"].as_i64().unwrap();
                                let result = json!({"content": [{"type": "text", "text": sum.to_string()}]});
                                let body = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
                                format!("{}{body}", head("200 OK", "application/json"))
                            }
                            _ if body.get("id").is_some() => {
                                let error = json!({"code": -32601, "message": "not found"});
                                let body = json!({"jsonrpc": "2.0", "id": body["id"], "error": error});
                                format!("{}{body}", head("200 OK", "application/json"))
                            }
                            _ => head("202 Accepted", "text/plain"),
                        };
                        let _ = stream.write_all(reply.as_bytes()).await;
                        return;
                    }
                    if path.contains("/models") {
                        let body = r#"{"data":[{"id":"small"},{"id":"large"}]}"#;
                        let _ = stream
                            .write_all((head("200 OK", "application/json") + body).as_bytes())
                            .await;
                        return;
                    }
                    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                    let seen = {
                        let mut log = log.lock().unwrap();
                        log.push(body.clone());
                        log.len()
                    };
                    let reply = decide(&body, &last, seen);
                    if matches!(reply, Reply::Overloaded) {
                        let body = r#"{"error":{"message":"Overloaded"}}"#;
                        let _ = stream
                            .write_all((head("529 Overloaded", "application/json") + body).as_bytes())
                            .await;
                        return;
                    }
                    let events = if path.contains("/chat/completions") {
                        openai(&reply)
                    } else {
                        anthropic(&reply, seen)
                    };
                    let _ = stream
                        .write_all(head("200 OK", "text/event-stream").as_bytes())
                        .await;
                    for event in events {
                        let _ = stream.write_all(format!("data: {event}\n\n").as_bytes()).await;
                    }
                    if matches!(reply, Reply::Slow) {
                        for i in 0..1000 {
                            let delta = json!({"type": "content_block_delta", "index": 0,
                                "delta": {"type": "text_delta", "text": format!("word{i} ")}});
                            if stream
                                .write_all(format!("data: {delta}\n\n").as_bytes())
                                .await
                                .is_err()
                            {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                });
            }
        });
        Self { url, requests }
    }

    pub fn request(&self, index: usize) -> Value {
        self.requests.lock().unwrap()[index].clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

pub const PAGE_CONFIG: &str =
    r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"page":{"path":"page.ts"}}}"#;

pub const FLOOD_CONFIG: &str = r#"{"plugins":{"flood":{"path":"flood.ts"}}}"#;

pub struct Home {
    pub dir: tempfile::TempDir,
    pub model: Model,
}

impl Home {
    /// Adds the `open_page` tool that [`PAGE_CONFIG`] enables.
    pub fn write_page_plugin(&self) {
        let code = r#"import { definePlugin } from "@rholet/sdk";

export default definePlugin((rholet) => {
  rholet.tools.register({
    name: "open_page",
    description: "Asks to open a page",
    parameters: { type: "object", properties: { url: { type: "string" } }, required: ["url"] },
    permission: () => ({ kind: "none", title: "open a page" }),
    async run({ url }, { callId, signal }) {
      const answer = await rholet.elicitations.request({ message: "Enter your API key", url, call_id: callId }, { signal });
      return { content: JSON.stringify(answer) };
    },
  });
});
"#;
        std::fs::write(self.path("config/rholet/page.ts"), code).unwrap();
    }

    /// Adds the `flood` tool that [`FLOOD_CONFIG`] enables. Its result is too large for the event
    /// queue of a client, so the events right after it are dropped.
    pub fn write_flood_plugin(&self) {
        let code = r#"export default (rholet) => {
  rholet.tools.register({
    name: "flood",
    description: "Returns a large image",
    parameters: { type: "object", properties: {} },
    permission: () => ({ kind: "none", title: "flood" }),
    run: () => ({ content: [{ type: "image", media_type: "image/png", data: "A".repeat(9 * 1024 * 1024) }] }),
  });
};
"#;
        std::fs::write(self.path("config/rholet/flood.ts"), code).unwrap();
    }

    pub async fn new(extra_config: &str) -> Self {
        let model = Model::start().await;
        let dir = tempfile::Builder::new().prefix("rh").tempdir().unwrap();
        let home = Self { dir, model };
        fs::create_dir_all(home.project()).unwrap();
        fs::create_dir_all(home.path("config/rholet")).unwrap();
        home.configure(extra_config);
        home
    }

    pub fn configure(&self, extra: &str) {
        let url = &self.model.url;
        let mut config = json!({
            "model": "anthropic/test",
            "plugins": {
                "anthropic": {"config": {"base_url": url, "api_key": "k"}},
                "openai": {"config": {"base_url": format!("{url}/v1"), "api_key": "k"}},
                "agent-loop": {"config": {"retry_base_ms": 10}},
            }
        });
        if !extra.trim().is_empty() {
            merge_json(&mut config, serde_json::from_str(extra).unwrap());
        }
        fs::write(
            self.path("config/rholet/config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn project(&self) -> PathBuf {
        fs::canonicalize(self.dir.path()).unwrap().join("project")
    }

    pub fn write(&self, name: &str, text: &str) {
        let path = self.project().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.project().join(name)).ok()
    }

    fn env(&self) -> [(&'static str, PathBuf); 5] {
        [
            ("HOME", self.path("home")),
            ("XDG_CONFIG_HOME", self.path("config")),
            ("XDG_DATA_HOME", self.path("data")),
            ("XDG_STATE_HOME", self.path("state")),
            ("XDG_RUNTIME_DIR", self.path("run")),
        ]
    }

    pub fn paths(&self) -> Paths {
        Paths {
            config_dir: self.path("config/rholet"),
            data_dir: self.path("data/rholet"),
            state_dir: self.path("state/rholet"),
            runtime_dir: self.path("run/rholet"),
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(RH);
        command
            .args(args)
            .envs(self.env())
            .current_dir(self.project())
            .stdin(Stdio::null());
        command
    }

    pub async fn rh(&self, args: &[&str]) -> Output {
        self.output(self.command(args)).await
    }

    pub async fn output(&self, mut command: Command) -> Output {
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    pub async fn ok(&self, args: &[&str]) -> String {
        let output = self.rh(args).await;
        assert!(
            output.status.success(),
            "rh {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
    }

    pub async fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args).await).unwrap()
    }

    fn write_wrapper(&self, name: &str, setup: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = self.path(name);
        let env: Vec<_> = self
            .env()
            .iter()
            .map(|(k, v)| format!("{k}='{}'", v.display()))
            .collect();
        fs::write(
            &wrapper,
            format!("#!/bin/sh\n{setup}\nexec env {} {RH} \"$@\"\n", env.join(" ")),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Local(LocalBroker::new(self.paths(), self.write_wrapper("rh", "")))
    }

    pub fn endpoint_with_file_size_limit(&self, blocks: usize) -> Endpoint {
        let setup = format!("trap '' XFSZ 2>/dev/null || true\nulimit -f {blocks}");
        Endpoint::Local(LocalBroker::new(
            self.paths(),
            self.write_wrapper(&format!("rh-limit-{blocks}"), &setup),
        ))
    }

    pub async fn broker(&self) -> Broker {
        self.endpoint().connect().await.unwrap()
    }

    pub async fn create(&self) -> SessionId {
        let cwd = Some(self.project().to_str().unwrap().to_owned());
        self.broker()
            .await
            .create(CreateParams {
                cwd,
                ..Default::default()
            })
            .await
            .unwrap()
    }

    pub async fn attach(&self, id: &SessionId) -> Client {
        let session = self.broker().await.attach(id.as_str()).await.unwrap();
        let live = Live::subscribe(&session.rpc).await.unwrap();
        Client {
            session,
            live,
            events: Vec::new(),
        }
    }

    pub async fn session(&self) -> Client {
        let id = self.create().await;
        self.attach(&id).await
    }

    pub fn pid(&self, id: &SessionId) -> u32 {
        rholet_store::lock::probe(&self.paths().lock_file(id))
            .expect("the session runs")
            .pid
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        for entry in fs::read_dir(self.paths().sessions_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Some(live) = rholet_store::lock::probe(&entry.path().join("lock")) {
                kill(live.pid, "TERM");
            }
        }
    }
}

pub fn kill(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([&format!("-{signal}"), &pid.to_string()])
        .status();
}

pub fn pid_is_live(pid: &str) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .unwrap()
        .stdout;
    let status = String::from_utf8_lossy(&output).trim().to_owned();
    !status.is_empty() && !status.starts_with('Z')
}

/// Differs between test processes, so that `is_running` never finds the command of another run.
pub fn long_sleep(seconds: u32) -> String {
    format!("sleep {seconds}.{}", std::process::id())
}

pub fn is_running(pattern: &str) -> bool {
    let output = Command::new("ps")
        .args(["-eo", "stat=,args="])
        .output()
        .unwrap()
        .stdout;
    let output = String::from_utf8_lossy(&output).into_owned();
    output
        .lines()
        .any(|l| l.contains(pattern) && !l.trim_start().starts_with('Z'))
}

pub async fn eventually(what: &str, check: impl AsyncFn() -> bool) {
    for _ in 0..500 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

pub struct Client {
    pub session: SessionConnection,
    pub live: Live,
    pub events: Vec<EventEnvelope>,
}

impl Client {
    pub async fn call(&self, method: &str, params: Value) -> Value {
        self.session
            .rpc
            .call(method, params)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    pub async fn error(&self, method: &str, params: Value) -> rholet_protocol::ErrorObject {
        self.session.rpc.call::<Value>(method, params).await.unwrap_err()
    }

    pub async fn prompt(&self, text: &str) -> Value {
        self.call("session.prompt", json!({"text": text})).await
    }

    pub async fn next(&mut self) -> Event {
        let next = tokio::time::timeout(Duration::from_secs(20), self.session.notifications.recv());
        let notification = next
            .await
            .expect("an event arrives in time")
            .expect("the connection is open");
        match Update::read(notification).unwrap() {
            Some(Update::Event(event)) => {
                self.live.apply(&event);
                self.events.push((*event).clone());
                event.event
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    pub async fn until(&mut self, wanted: impl Fn(&Event) -> bool) -> Event {
        loop {
            let event = self.next().await;
            if wanted(&event) {
                return event;
            }
        }
    }

    pub async fn until_idle(&mut self) {
        self.until(|e| matches!(e, Event::TurnFinished { .. })).await;
    }

    pub async fn ask(&mut self, text: &str) -> String {
        self.prompt(text).await;
        self.until_idle().await;
        self.live.0.state.final_text().unwrap_or_default()
    }

    pub fn state(&self) -> &rholet_protocol::SessionState {
        &self.live.0.state
    }
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    path.as_ref().exists()
}
