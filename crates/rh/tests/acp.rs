mod common;

use base64::Engine as _;
use common::{Home, eventually};
use serde_json::{Value, json};
use std::fs;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Acp {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    next_id: u64,
    updates: Vec<Value>,
    permission_requests: Vec<Value>,
    permission_option: &'static str,
    auto_permissions: bool,
    elicitation_requests: Vec<Value>,
    auto_elicitations: bool,
}

impl Acp {
    async fn start(home: &Home) -> Self {
        Self::start_with_elicitation(home, json!({"form": {}})).await
    }

    async fn start_with_elicitation(home: &Home, elicitation: Value) -> Self {
        Self::start_command(home.command(&["acp"]), elicitation).await
    }

    async fn start_command(mut command: std::process::Command, elicitation: Value) -> Self {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = tokio::process::Command::from(command).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut acp = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
            updates: Vec::new(),
            permission_requests: Vec::new(),
            permission_option: "allow",
            auto_permissions: true,
            elicitation_requests: Vec::new(),
            auto_elicitations: true,
        };
        let initialize = acp
            .call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {"session": {"notices": {}}, "elicitation": elicitation},
                    "clientInfo": {"name": "acp-test", "version": "0"},
                }),
            )
            .await;
        assert_eq!(initialize["protocolVersion"], 1);
        assert_eq!(initialize["agentCapabilities"]["loadSession"], true);
        acp
    }

    async fn write(&mut self, value: Value) {
        let mut line = serde_json::to_string(&value).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    async fn read_message(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read = tokio::time::timeout(Duration::from_secs(10), self.stdout.read_line(&mut line))
                .await
                .expect("timed out waiting for an ACP message")
                .unwrap();
            assert_ne!(read, 0, "the ACP server closed stdout");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "elicitation/create" {
                self.elicitation_requests.push(message.clone());
                if self.auto_elicitations {
                    self.write(json!({
                        "jsonrpc": "2.0",
                        "id": message["id"].clone(),
                        "result": {"action": "cancel"},
                    }))
                    .await;
                    continue;
                }
                return message;
            }
            if message["method"] == "session/request_permission" {
                self.permission_requests.push(message.clone());
                let outcome = if self.permission_option == "cancelled" {
                    json!({"outcome": "cancelled"})
                } else {
                    json!({"outcome": "selected", "optionId": self.permission_option})
                };
                if self.auto_permissions {
                    self.write(json!({
                        "jsonrpc": "2.0",
                        "id": message["id"].clone(),
                        "result": {"outcome": outcome},
                    }))
                    .await;
                    continue;
                }
                return message;
            }
            return message;
        }
    }

    async fn wait_response(&mut self, id: u64) -> std::result::Result<Value, Value> {
        loop {
            let message = self.read_message().await;
            if message["method"] == "session/update" {
                self.updates.push(message.clone());
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(error.clone());
                }
                return Ok(message["result"].clone());
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        self.wait_response(id)
            .await
            .unwrap_or_else(|error| panic!("{method}: {error}"))
    }

    async fn new_session(&mut self, home: &Home) -> String {
        let response = self
            .call("session/new", json!({"cwd": home.project(), "mcpServers": []}))
            .await;
        response["sessionId"].as_str().unwrap().to_owned()
    }

    async fn prompt(&mut self, session: &str, text: &str) -> Value {
        self.prompt_blocks(session, json!([{"type": "text", "text": text}]))
            .await
    }

    async fn prompt_blocks(&mut self, session: &str, prompt: Value) -> Value {
        self.call(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": prompt,
            }),
        )
        .await
    }

    fn update_texts(&self, kind: &str) -> String {
        self.updates
            .iter()
            .filter(|message| message["params"]["update"]["sessionUpdate"] == kind)
            .filter_map(|message| message["params"]["update"]["content"]["text"].as_str())
            .collect()
    }
}

impl Drop for Acp {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

#[tokio::test]
async fn acp_prompt_streams_and_completes() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;

    let response = acp.prompt(&session, "hello").await;

    assert_eq!(response["stopReason"], "end_turn");
    assert_eq!(acp.update_texts("agent_thought_chunk"), "hmm");
    assert_eq!(acp.update_texts("agent_message_chunk"), "echo: hello");
    assert_eq!(home.model.count(), 1);
}

#[tokio::test]
async fn acp_permission_request_controls_a_tool_call() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;

    let response = acp
        .prompt(&session, r#"call bash {"command": "echo yes > acp.txt"}"#)
        .await;

    assert_eq!(response["stopReason"], "end_turn");
    assert_eq!(home.read("acp.txt").unwrap(), "yes\n");
    assert_eq!(acp.permission_requests.len(), 1);
    let options = acp.permission_requests[0]["params"]["options"]
        .as_array()
        .unwrap();
    assert!(options.iter().any(|option| option["optionId"] == "allow"));
    let tool_kinds: Vec<_> = acp
        .updates
        .iter()
        .filter_map(|message| message["params"]["update"]["kind"].as_str())
        .collect();
    assert!(tool_kinds.contains(&"execute"));
}

#[tokio::test]
async fn acp_tool_locations_are_absolute() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;

    for (path, expected) in [
        ("notes.txt", home.project().join("notes.txt")),
        (".", home.project()),
        ("~/notes.txt", home.path("home/notes.txt")),
        ("/notes.txt", "/notes.txt".into()),
    ] {
        acp.updates.clear();
        let call = format!("call read {}", json!({"path": path}));
        acp.prompt(&session, &call).await;
        let locations: Vec<_> = acp
            .updates
            .iter()
            .filter_map(|message| message["params"]["update"]["locations"][0]["path"].as_str())
            .collect();
        assert!(!locations.is_empty(), "{path}");
        assert!(
            locations.iter().all(|found| *found == expected.to_str().unwrap()),
            "{path}: {locations:?}"
        );
    }
}

#[tokio::test]
async fn acp_runs_a_tool_only_as_far_as_the_user_allowed_it() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let call = r#"call bash {"command": "echo yes >> acp.txt"}"#;

    for refusal in ["cancelled", "deny", "unknown"] {
        acp.permission_option = refusal;
        acp.prompt(&session, call).await;
        assert_eq!(home.read("acp.txt"), None, "{refusal}");
    }
    assert_eq!(acp.permission_requests.len(), 3);

    acp.permission_option = "allow";
    acp.prompt(&session, call).await;
    assert_eq!(home.read("acp.txt").unwrap(), "yes\n");
    acp.permission_option = "allow_always";
    acp.prompt(&session, call).await;
    assert_eq!(acp.permission_requests.len(), 5);

    acp.prompt(&session, call).await;
    assert_eq!(acp.permission_requests.len(), 5);
    assert_eq!(home.read("acp.txt").unwrap(), "yes\nyes\nyes\n");
}

#[tokio::test]
async fn acp_reports_no_location_in_the_unknown_home_of_a_remote() {
    let home = Home::new("").await;
    let mut server = home.command(&["serve", "--listen", "127.0.0.1:0"]);
    server.stdout(Stdio::piped());
    let mut server = tokio::process::Command::from(server)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut url)
        .await
        .unwrap();
    let token = home.ok(&["serve", "--print-token"]).await;
    let command = home.command(&["--remote", url.trim(), "--token", &token, "acp"]);
    let mut acp = Acp::start_command(command, json!({"form": {}})).await;
    let session = acp.new_session(&home).await;

    for (path, expected) in [
        ("~/notes.txt", None),
        ("notes.txt", Some(home.project().join("notes.txt"))),
    ] {
        acp.updates.clear();
        let call = format!("call read {}", json!({"path": path}));
        acp.prompt(&session, &call).await;
        let calls: Vec<_> = acp
            .updates
            .iter()
            .map(|message| &message["params"]["update"])
            .filter(|update| update["toolCallId"].is_string())
            .collect();
        assert!(!calls.is_empty(), "{path}");
        for call in calls {
            let found = call["locations"][0]["path"].as_str();
            assert_eq!(found, expected.as_ref().and_then(|path| path.to_str()), "{call}");
        }
    }
}

#[tokio::test]
async fn acp_cancel_stops_the_prompt() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let id = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "slow"}],
            }),
        )
        .await;

    let mut cancelled = false;
    let response = loop {
        let message = acp.read_message().await;
        if message["method"] == "session/update" {
            acp.updates.push(message.clone());
            if !cancelled && message["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                acp.notify("session/cancel", json!({"sessionId": session})).await;
                cancelled = true;
            }
        }
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            break message;
        }
    };

    assert!(cancelled);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
}

#[tokio::test]
async fn acp_cancel_sent_right_after_the_prompt_stops_it() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let id = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    acp.notify("session/cancel", json!({"sessionId": session})).await;

    let response = acp.wait_response(id).await.unwrap();

    assert_eq!(response["stopReason"], "cancelled");
    assert_eq!(acp.prompt(&session, "again").await["stopReason"], "end_turn");
}

#[tokio::test]
async fn acp_lists_loads_resumes_closes_and_deletes_sessions() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    assert_eq!(
        acp.prompt(&session, "remember me").await["stopReason"],
        "end_turn"
    );

    let list = acp.call("session/list", json!({})).await;
    let sessions = list["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|entry| entry["sessionId"] == session));

    acp.updates.clear();
    acp.call(
        "session/load",
        json!({"sessionId": session, "cwd": home.project(), "mcpServers": []}),
    )
    .await;
    assert!(acp.update_texts("user_message_chunk").contains("remember me"));
    assert!(
        acp.update_texts("agent_message_chunk")
            .contains("echo: remember me")
    );

    acp.call("session/close", json!({"sessionId": session})).await;
    acp.call(
        "session/resume",
        json!({"sessionId": session, "cwd": home.project(), "mcpServers": []}),
    )
    .await;
    acp.call("session/delete", json!({"sessionId": session})).await;

    let list = acp.call("session/list", json!({})).await;
    assert!(
        !list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session)
    );
}

#[tokio::test]
async fn acp_large_image_prompt_survives_subscription_lag() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let data = base64::engine::general_purpose::STANDARD.encode(vec![0; 9 * 1024 * 1024]);

    let response = acp
        .prompt_blocks(
            &session,
            json!([
                {"type": "text", "text": "hello"},
                {"type": "image", "data": data, "mimeType": "image/png"},
            ]),
        )
        .await;

    assert_eq!(response["stopReason"], "end_turn");
    assert_eq!(acp.update_texts("agent_message_chunk"), "echo: hello");
}

#[tokio::test]
async fn acp_catches_up_with_what_happened_while_events_were_dropped() {
    let home = Home::new(common::FLOOD_CONFIG).await;
    home.write_flood_plugin();
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let other = home.attach(&session.as_str().into()).await;
    let pid = acp.child.id().unwrap();

    common::kill(pid, "STOP");
    other.prompt("call flood {}").await;
    other.call("session.wait", json!({})).await;
    other
        .prompt(r#"call bash {"command": "echo yes > acp.txt"}"#)
        .await;
    eventually("the command waits for approval", async || {
        other.call("approval.list", json!({})).await != json!([])
    })
    .await;
    common::kill(pid, "CONT");

    while acp.update_texts("agent_message_chunk").matches("done: ").count() < 2 {
        let message = acp.read_message().await;
        acp.updates.push(message);
    }

    assert_eq!(acp.permission_requests.len(), 1);
    let tools: Vec<_> = acp
        .updates
        .iter()
        .map(|message| &message["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .map(|update| update["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["flood", "bash"]);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_symlinked_cwd_lists_loads_and_resumes() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let link = home.path("project-link");
    std::os::unix::fs::symlink(home.project(), &link).unwrap();
    let response = acp
        .call("session/new", json!({"cwd": link, "mcpServers": []}))
        .await;
    let session = response["sessionId"].as_str().unwrap().to_owned();

    let list = acp.call("session/list", json!({"cwd": link})).await;
    assert!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session)
    );
    acp.call(
        "session/load",
        json!({"sessionId": session, "cwd": link, "mcpServers": []}),
    )
    .await;
    acp.call("session/close", json!({"sessionId": session})).await;
    acp.call(
        "session/resume",
        json!({"sessionId": session, "cwd": link, "mcpServers": []}),
    )
    .await;
}

#[tokio::test]
async fn acp_cancel_interrupts_the_prompt_submit_hook() {
    let home = Home::new(
        r#"{"plugins":{"hooks":{"config":{"hooks":[{"on":"prompt.submit","command":"touch submitting; sleep 30"}]}}}}"#,
    )
    .await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let id = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    eventually("the submit hook starts", async || {
        home.read("submitting").is_some()
    })
    .await;

    acp.notify("session/cancel", json!({"sessionId": session})).await;
    let response = acp
        .wait_response(id)
        .await
        .unwrap_or_else(|error| panic!("prompt: {error}"));

    assert_eq!(response["stopReason"], "cancelled");
    assert_eq!(home.model.count(), 0);
}

#[tokio::test]
async fn acp_cancel_interrupts_command_expansion() {
    let home = Home::new(
        r#"{"plugins":{"expand":{"path":"expand.ts"},"hooks":{"config":{"hooks":[{"on":"command.before","command":"touch commanding; sleep 30"}]}}}}"#,
    )
    .await;
    fs::write(
        home.path("config/rholet/expand.ts"),
        "export default (r) => { r.commands.register({ name: 'expand', run: (args) => ({ prompt: `expanded ${args}` }) }) }",
    )
    .unwrap();
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let id = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "/expand hello"}],
            }),
        )
        .await;
    eventually("the command hook starts", async || {
        home.read("commanding").is_some()
    })
    .await;

    acp.notify("session/cancel", json!({"sessionId": session})).await;
    let response = acp
        .wait_response(id)
        .await
        .unwrap_or_else(|error| panic!("prompt: {error}"));

    assert_eq!(response["stopReason"], "cancelled");
    assert_eq!(home.model.count(), 0);
}

#[tokio::test]
async fn acp_refreshes_available_commands() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    home.write(
        ".agents/skills/fresh-skill/SKILL.md",
        "---\nname: fresh-skill\ndescription: Handles fresh work. Use when the task is fresh.\n---\n\nFresh instructions.\n",
    );

    assert_eq!(acp.prompt(&session, "hello").await["stopReason"], "end_turn");
    loop {
        let found = acp.updates.iter().any(|message| {
            message["params"]["update"]["sessionUpdate"] == "available_commands_update"
                && message["params"]["update"]["availableCommands"]
                    .as_array()
                    .is_some_and(|commands| commands.iter().any(|command| command["name"] == "fresh-skill"))
        });
        if found {
            break;
        }
        let message = acp.read_message().await;
        if message["method"] == "session/update" {
            acp.updates.push(message);
        }
    }
}

#[tokio::test]
async fn acp_close_cancels_a_waiting_approval() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    acp.auto_permissions = false;
    let session = acp.new_session(&home).await;
    acp.send_request(
        "session/prompt",
        json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": r#"call bash {"command": "echo yes > acp.txt"}"#}],
        }),
    )
    .await;
    while acp.permission_requests.is_empty() {
        let message = acp.read_message().await;
        if message["method"] == "session/update" {
            acp.updates.push(message);
        }
    }

    acp.call("session/close", json!({"sessionId": session})).await;

    let id: rholet_protocol::SessionId = session.as_str().into();
    let client = home.attach(&id).await;
    assert!(
        client.state().approvals.is_empty(),
        "{:?}",
        client.state().approvals
    );
    assert!(
        matches!(
            client.state().last_outcome.as_ref(),
            Some(rholet_protocol::TurnOutcome::Cancelled)
        ),
        "{:?}",
        client.state().last_outcome
    );
}

#[tokio::test]
async fn acp_rejects_an_embedded_binary_it_cannot_deliver() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    let id = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{
                    "type": "resource",
                    "resource": {"uri": "file:///document.pdf", "mimeType": "application/pdf", "blob": "JVBERi0x"}
                }],
            }),
        )
        .await;

    let error = acp.wait_response(id).await.unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("embedded binary resources"),
        "{error}"
    );
    assert_eq!(home.model.count(), 0);
}

#[tokio::test]
async fn acp_loads_history_after_the_cwd_is_moved() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    assert_eq!(
        acp.prompt(&session, "remember me").await["stopReason"],
        "end_turn"
    );
    acp.call("session/close", json!({"sessionId": session})).await;
    let cwd = home.project();
    fs::rename(&cwd, home.path("moved-project")).unwrap();

    let list = acp.call("session/list", json!({"cwd": cwd})).await;
    assert!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session)
    );
    acp.updates.clear();
    acp.call(
        "session/load",
        json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
    )
    .await;

    assert!(acp.update_texts("user_message_chunk").contains("remember me"));
}

#[tokio::test]
async fn acp_changes_the_model_within_a_session() {
    let home = Home::new("").await;
    let mut acp = Acp::start(&home).await;
    let cwd = home.project();

    let created = acp
        .call("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await;
    let session = created["sessionId"].as_str().unwrap().to_owned();
    let options = created["configOptions"].as_array().unwrap();
    let model_option = options
        .iter()
        .find(|opt| opt["id"] == "model")
        .expect("new_session exposes the model config option");
    assert_eq!(model_option["category"], "model");
    assert_eq!(model_option["currentValue"], "anthropic/test");

    let updated = acp
        .call(
            "session/set_config_option",
            json!({
                "sessionId": session,
                "configId": "model",
                "value": "anthropic/next",
            }),
        )
        .await;
    let updated_option = updated["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|opt| opt["id"] == "model")
        .unwrap();
    assert_eq!(updated_option["currentValue"], "anthropic/next");

    assert_eq!(
        acp.prompt(&session, "use the new model").await["stopReason"],
        "end_turn"
    );
    let last_request = home.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_request["model"], "next");

    acp.call("session/close", json!({"sessionId": session})).await;
    let resumed = acp
        .call(
            "session/resume",
            json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    let resumed_option = resumed["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|opt| opt["id"] == "model")
        .unwrap();
    assert_eq!(resumed_option["currentValue"], "anthropic/next");

    // External model update notifies ACP clients via config_option_update.
    acp.updates.clear();
    let id: rholet_protocol::SessionId = session.as_str().into();
    let client = home.attach(&id).await;
    client
        .session
        .rpc
        .call::<Value>(
            rholet_protocol::method::session::UPDATE,
            json!({"model": "anthropic/external"}),
        )
        .await
        .unwrap();
    loop {
        let message = acp.read_message().await;
        if message["method"] == "session/update"
            && message["params"]["update"]["sessionUpdate"] == "config_option_update"
        {
            let current = message["params"]["update"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|opt| opt["id"] == "model")
                .unwrap()["currentValue"]
                .clone();
            if current == "anthropic/external" {
                break;
            }
        }
    }

    // Reject unknown config options.
    let bad_id = acp
        .send_request(
            "session/set_config_option",
            json!({
                "sessionId": session,
                "configId": "unknown",
                "value": "x",
            }),
        )
        .await;
    assert!(acp.wait_response(bad_id).await.is_err());

    // Initial configOptions can set the model on session/new.
    let with_initial = acp
        .call(
            "session/new",
            json!({
                "cwd": cwd,
                "mcpServers": [],
                "configOptions": [{"configId": "model", "value": "anthropic/initial"}],
            }),
        )
        .await;
    let initial_option = with_initial["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|opt| opt["id"] == "model")
        .unwrap();
    assert_eq!(initial_option["currentValue"], "anthropic/initial");

    // Empty "Unset" value is accepted when no model is configured.
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(home.paths().config_file()).unwrap()).unwrap();
    cfg.as_object_mut().unwrap().remove("model");
    fs::write(home.paths().config_file(), serde_json::to_string(&cfg).unwrap()).unwrap();
    let unset_session = acp
        .call(
            "session/new",
            json!({
                "cwd": cwd,
                "mcpServers": [],
                "configOptions": [{"configId": "model", "value": ""}],
            }),
        )
        .await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let unset_reply = acp
        .call(
            "session/set_config_option",
            json!({
                "sessionId": unset_session,
                "configId": "model",
                "value": "",
            }),
        )
        .await;
    let unset_option = unset_reply["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|opt| opt["id"] == "model")
        .unwrap();
    assert_eq!(unset_option["currentValue"], "");
}

#[tokio::test]
async fn acp_is_notified_when_reload_clears_the_model() {
    let home = Home::new(r#"{"plugins":{"anthropic":{"enabled":false}}}"#).await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;

    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(home.paths().config_file()).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("model");
    fs::write(
        home.paths().config_file(),
        serde_json::to_string(&config).unwrap(),
    )
    .unwrap();
    let id: rholet_protocol::SessionId = session.as_str().into();
    let client = home.attach(&id).await;
    client.call("config.reload", json!({})).await;

    loop {
        let message = acp.read_message().await;
        if message["method"] != "session/update"
            || message["params"]["update"]["sessionUpdate"] != "config_option_update"
        {
            continue;
        }
        let model = message["params"]["update"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model")
            .unwrap();
        if model["currentValue"] == "" {
            assert_eq!(model["options"][0]["name"], "Unset");
            break;
        }
    }
}

#[tokio::test]
async fn acp_forwards_an_elicitation_form_and_returns_its_content() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut acp = Acp::start(&home).await;
    let session = acp.new_session(&home).await;
    acp.auto_elicitations = false;
    let prompt = acp
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": r#"call ask_user {"message":"Need input","questions":[{"key":"choice","question":"Pick one","options":["first","second"],"required":true},{"key":"notes","question":"Notes","type":"text"}]}"#}],
            }),
        )
        .await;

    let request = loop {
        let message = acp.read_message().await;
        if message["method"] == "session/update" {
            acp.updates.push(message);
            continue;
        }
        break message;
    };
    assert_eq!(request["method"], "elicitation/create");
    let params = &request["params"];
    assert_eq!(params["mode"], "form");
    assert_eq!(params["message"], "Need input");
    assert_eq!(params["sessionId"], session);
    assert!(params["toolCallId"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(
        params["requestedSchema"]["properties"]["choice"]["enum"],
        json!(["first", "second"])
    );
    assert!(params["requestedSchema"].get("required").is_none());
    assert_eq!(
        params["requestedSchema"]["properties"]["choice"]["_meta"]["rholet:required-alternative"],
        json!("choice_custom")
    );
    acp.write(json!({
        "jsonrpc": "2.0",
        "id": request["id"].clone(),
        "result": {"action": "accept", "content": {"notes": "keep me"}},
    }))
    .await;
    let retry = loop {
        let message = acp.read_message().await;
        if message["method"] == "session/update" {
            acp.updates.push(message);
            continue;
        }
        break message;
    };
    assert_eq!(retry["method"], "elicitation/create");
    assert!(
        retry["params"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("choice or choice_custom")),
        "{retry}"
    );
    assert_eq!(
        retry["params"]["requestedSchema"]["properties"]["notes"]["default"],
        json!("keep me")
    );
    acp.write(json!({
        "jsonrpc": "2.0",
        "id": retry["id"].clone(),
        "result": {
            "action": "accept",
            "content": {"choice": "first", "choice_custom": "custom answer"}
        },
    }))
    .await;

    let response = acp
        .wait_response(prompt)
        .await
        .unwrap_or_else(|error| panic!("prompt: {error}"));
    assert_eq!(response["stopReason"], "end_turn");
    let text = acp.update_texts("agent_message_chunk");
    assert!(text.contains(r#""action":"accept""#), "{text}");
    assert!(text.contains(r#""choice":"custom answer""#), "{text}");
}

#[tokio::test]
async fn acp_asks_a_capable_client_to_open_a_page() {
    let home = Home::new(common::PAGE_CONFIG).await;
    home.write_page_plugin();
    let mut acp = Acp::start_with_elicitation(&home, json!({"form": {}, "url": {}})).await;
    acp.auto_elicitations = false;
    let session = acp.new_session(&home).await;
    let prompt = acp
        .send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": r#"call open_page {"url":"https://example.com/key"}"#}]}),
        )
        .await;
    let request = loop {
        let message = acp.read_message().await;
        if message["method"] == "elicitation/create" {
            break message;
        }
    };
    let params = &request["params"];
    assert_eq!(params["mode"], "url");
    assert_eq!(params["url"], "https://example.com/key");
    assert_eq!(params["message"], "Enter your API key");
    assert!(params["elicitationId"].as_str().is_some_and(|id| !id.is_empty()));
    acp.write(json!({"jsonrpc": "2.0", "id": request["id"], "result": {"action": "accept"}}))
        .await;
    acp.wait_response(prompt).await.unwrap();
    let text = acp.update_texts("agent_message_chunk");
    assert!(text.contains(r#""action":"accept""#), "{text}");
}

#[tokio::test]
async fn acp_cancels_an_elicitation_when_the_client_has_no_form_support() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut acp = Acp::start_with_elicitation(&home, json!({"url": {}})).await;
    let session = acp.new_session(&home).await;

    let response = acp
        .prompt(
            &session,
            r#"call ask_user {"message":"Need input","questions":[{"key":"answer","question":"Say something","type":"text"}]}"#,
        )
        .await;

    assert_eq!(response["stopReason"], "end_turn");
    assert!(acp.elicitation_requests.is_empty());
    let text = acp.update_texts("agent_message_chunk");
    assert!(text.contains("cannot display the input form"), "{text}");
    assert!(text.contains(r#""action":"cancel""#), "{text}");
}
