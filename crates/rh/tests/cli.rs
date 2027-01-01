mod common;

use common::*;
use serde_json::{Value, json};
use std::{fs, io::Write, os::unix::fs::PermissionsExt, process::Stdio};

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn run_prints_the_answer_and_nothing_else_on_stdout() {
    let home = Home::new("").await;
    let output = home.rh(&["run", "hello", "there"]).await;
    assert_eq!(String::from_utf8_lossy(&output.stdout), "echo: hello there\n");
    let many = home.rh(&["run", "many"]).await;
    assert!(
        many.status.success(),
        "rh run many: {}",
        String::from_utf8_lossy(&many.stderr)
    );
    let mut expected = vec![b'x'; 512 * 120];
    expected.push(b'\n');
    assert_eq!(
        many.stdout, expected,
        "stdout is the confirmed answer exactly once"
    );
    assert_eq!(home.json(&["list", "--json"]).await[0]["status"], "stopped");

    let mut command = home.command(&["run", "--json"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"from stdin\n").unwrap();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.last().unwrap()["type"], "turn.finished");
    assert!(
        events
            .windows(2)
            .all(|w| w[0]["seq"].as_u64() < w[1]["seq"].as_u64())
    );
}

#[tokio::test]
async fn run_stops_the_session_it_started_when_the_prompt_is_refused() {
    let home = Home::new("").await;
    let output = home.rh(&["run", "/model nonsense"]).await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("provider/model"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(home.json(&["list", "--json"]).await[0]["status"], "stopped");
}

#[tokio::test]
async fn run_answers_an_approval_that_was_requested_while_events_were_dropped() {
    let home = Home::new(FLOOD_CONFIG).await;
    home.write_flood_plugin();
    let other = home.session().await;
    let id = other.state().meta.id.to_string();
    let approvals = async || other.call("approval.list", json!({})).await;
    other.prompt(r#"call bash {"command": "true"}"#).await;
    eventually("the first command waits for approval", async || {
        approvals().await != json!([])
    })
    .await;
    let first = approvals().await[0]["id"].clone();

    let prompt = r#"calls flood {} | bash {"command": "echo yes > run.txt"}"#;
    let mut command = home.command(&["run", "-s", &id, "--on-approval", "allow", prompt]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut run = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    eventually("the prompt is queued", async || {
        other.call("session.get", json!({})).await["state"]["queue"] != json!([])
    })
    .await;
    kill(run.id().unwrap(), "STOP");
    other
        .call(
            "approval.respond",
            json!({"approval_id": first, "decision": "allow"}),
        )
        .await;
    eventually("the second command waits for approval", async || {
        let open = approvals().await;
        open != json!([]) && open[0]["id"] != first
    })
    .await;
    kill(run.id().unwrap(), "CONT");

    let status = tokio::time::timeout(std::time::Duration::from_secs(20), run.wait())
        .await
        .expect("rh run answers the approval")
        .unwrap();
    assert!(status.success());
    assert_eq!(home.read("run.txt").unwrap(), "yes\n");
}

#[tokio::test]
async fn new_without_a_usable_prompt_starts_no_session() {
    let home = Home::new("").await;
    let output = home.rh(&["new", "-"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("the prompt is empty"));
    assert_eq!(home.json(&["list", "--json"]).await, json!([]));
}

#[tokio::test]
async fn show_does_not_call_a_running_tool_failed() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let command = long_sleep(60);
    let id = home.ok(&["new"]).await;
    home.ok(&["send", &id, &format!(r#"call bash {{"command": "{command}"}}"#)])
        .await;
    eventually("the command runs", async || {
        home.json(&["show", &id, "--json"]).await["state"]["tools"][0]["status"] == "running"
    })
    .await;
    let shown = home.ok(&["show", &id]).await;
    assert!(
        shown.ends_with(&format!("[bash] $ {command} (running)")),
        "{shown}"
    );
}

#[tokio::test]
async fn run_leaves_a_session_with_running_executions_alive() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let continued = home.path("continued.txt");
    let prompt = format!(
        r#"call bash {{"command":"sleep 1.2; echo continued > '{}'","timeout_seconds":1}}"#,
        continued.display()
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), home.rh(&["run", &prompt]))
        .await
        .expect("rh run finishes while the execution continues");
    assert!(
        output.status.success(),
        "rh run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("still has running executions"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    eventually("the execution finishes after rh exits", async || {
        fs::read_to_string(&continued).is_ok_and(|text| text.trim() == "continued")
    })
    .await;
    let sessions = home.json(&["list", "--json"]).await;
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let state = home.json(&["call", &id, "session.get"]).await;
    assert!(state["state"]["id"].as_str().is_some(), "the session stays alive");
    home.ok(&["stop", &id]).await;
}

#[tokio::test]
async fn run_cancels_a_form_it_cannot_display() {
    let home = Home::new("").await;
    let prompt =
        r#"call ask_user {"message":"Need input","questions":[{"key":"answer","question":"Say something"}]}"#;
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), home.rh(&["run", prompt]))
        .await
        .expect("rh run finishes instead of waiting for input");
    assert!(
        output.status.success(),
        "rh run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(r#""action":"cancel""#),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot display the input form"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn a_queued_run_does_not_cancel_the_current_turns_form() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let id = home.ok(&["new"]).await;
    let first = r#"calls bash {"command":"sleep 0.4"} | ask_user {"message":"Need input","questions":[{"key":"answer","question":"Say something"}]}"#;
    home.ok(&["send", &id, first]).await;

    let mut child = home.command(&["run", "-s", &id, "queued"]).spawn().unwrap();
    eventually("the second prompt is queued", async || {
        home.json(&["call", &id, "session.get"]).await["state"]["queue"]
            .as_array()
            .is_some_and(|queue| queue.len() == 1)
    })
    .await;
    eventually("the first turn opens its form", async || {
        home.json(&["call", &id, "session.get"]).await["state"]["elicitations"]
            .as_array()
            .is_some_and(|elicitations| elicitations.len() == 1)
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let state = home.json(&["call", &id, "session.get"]).await["state"].clone();
    assert_eq!(state["elicitations"].as_array().unwrap().len(), 1, "{state}");

    let _ = child.kill();
    let _ = child.wait();
    let _ = home.rh(&["cancel", &id, "--all"]).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn missing_ca_certificates_are_explained_and_do_not_hang() {
    let home = Home::new("").await;
    let empty = home.path("empty-ca.pem");
    fs::write(&empty, "").unwrap();
    let command = |args: &[&str]| {
        let mut command = home.command(args);
        command.env("SSL_CERT_FILE", &empty).env("SSL_CERT_DIR", "");
        command
    };
    let run = async |args: &[&str]| {
        tokio::time::timeout(std::time::Duration::from_secs(10), home.output(command(args)))
            .await
            .expect("rh finishes instead of hanging")
    };

    for args in [
        &["run", "hello"][..],
        &["login", "--no-browser", "--issuer", "http://127.0.0.1:9"][..],
    ] {
        let output = run(args).await;
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("CA certificates"), "{args:?}: {stderr}");
        assert!(stderr.contains("ca-certificates"), "{args:?}: {stderr}");
    }
}

#[tokio::test]
async fn run_continues_sessions_answers_approvals_and_reports_failure() {
    let home = Home::new("").await;
    let id = home.ok(&["new", "--title", "mine"]).await;
    let call = r#"call write {"path": "x", "content": "1"}"#;
    assert_eq!(
        home.ok(&["run", "-s", &id, "--on-approval", "deny", call]).await,
        "done: denied by the user"
    );
    assert_eq!(
        home.ok(&["run", "-s", &id[..20], "--on-approval", "allow", call])
            .await,
        "done: wrote x"
    );
    let list = home.json(&["list", "--json"]).await;
    assert_eq!(
        (&list[0]["title"], &list[0]["status"]),
        (&json!("mine"), &json!("idle"))
    );

    home.ok(&["send", &id, "/model nobody/x"]).await;
    let output = home.rh(&["run", "-s", &id, "hi"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no plugin provides the models of nobody"));
}

#[tokio::test]
async fn effort_is_configured_changed_and_sent_to_providers() {
    let home = Home::new(r#"{"effort":"low"}"#).await;
    let configured = home.ok(&["new"]).await;
    let configured_state = home.json(&["call", &configured, "session.get"]).await["state"].clone();
    assert_eq!(configured_state["effort"], "low");
    let id = home.ok(&["new", "--effort", "medium"]).await;
    let state = home.json(&["call", &id, "session.get"]).await["state"].clone();
    assert_eq!(state["effort"], "medium");

    assert_eq!(
        home.ok(&["send", &id, "/effort high"]).await,
        "effort set to high"
    );
    assert_eq!(home.ok(&["run", "-s", &id, "hi"]).await, "echo: hi");
    assert_eq!(home.model.request(0)["output_config"]["effort"], "high");

    assert_eq!(
        home.ok(&["send", &id, "/effort default"]).await,
        "effort set to default"
    );
    assert_eq!(home.ok(&["run", "-s", &id, "again"]).await, "echo: again");
    assert!(home.model.request(1)["output_config"].is_null());

    home.ok(&["send", &id, "/model openai/test"]).await;
    home.ok(&["send", &id, "/effort max"]).await;
    assert_eq!(home.ok(&["run", "-s", &id, "openai"]).await, "echo: openai");
    assert_eq!(home.model.request(2)["reasoning_effort"], "max");

    assert_eq!(
        home.ok(&["run", "-s", &id, "--effort", "low", "override"]).await,
        "echo: override"
    );
    assert_eq!(home.model.request(3)["reasoning_effort"], "low");

    let empty = home.rh(&["run", "-s", &id, "--effort", "high"]).await;
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("the prompt is empty"));
    let state = home.json(&["call", &id, "session.get"]).await["state"].clone();
    assert_eq!(state["effort"], "low");
}

#[tokio::test]
async fn effort_overrides_extra_body_and_default_removes_it() {
    let home = Home::new(
        r#"{"plugins":{
            "anthropic":{"config":{"extra_body":{"output_config":{"effort":"minimal","static_option":true}}}},
            "openai":{"config":{"extra_body":{"reasoning_effort":"minimal"}}}
        }}"#,
    )
    .await;
    let id = home.ok(&["new"]).await;

    assert_eq!(home.ok(&["run", "-s", &id, "static"]).await, "echo: static");
    assert_eq!(home.model.request(0)["output_config"]["effort"], "minimal");

    home.ok(&["send", &id, "/effort high"]).await;
    assert_eq!(home.ok(&["run", "-s", &id, "dynamic"]).await, "echo: dynamic");
    assert_eq!(home.model.request(1)["output_config"]["effort"], "high");
    assert_eq!(home.model.request(1)["output_config"]["static_option"], true);

    home.ok(&["send", &id, "/effort default"]).await;
    assert_eq!(home.ok(&["run", "-s", &id, "reset"]).await, "echo: reset");
    assert!(home.model.request(2)["output_config"]["effort"].is_null());
    assert_eq!(home.model.request(2)["output_config"]["static_option"], true);

    home.ok(&["send", &id, "/model openai/test"]).await;
    assert_eq!(
        home.ok(&["run", "-s", &id, "openai reset"]).await,
        "echo: openai reset"
    );
    assert!(home.model.request(3)["reasoning_effort"].is_null());

    home.ok(&["send", &id, "/effort max"]).await;
    assert_eq!(
        home.ok(&["run", "-s", &id, "openai dynamic"]).await,
        "echo: openai dynamic"
    );
    assert_eq!(home.model.request(4)["reasoning_effort"], "max");
}

#[tokio::test]
async fn approvals_can_be_found_and_answered_from_scripts() {
    let home = Home::new("").await;
    let id = home
        .ok(&["new", r#"call write {"path": "x", "content": "1"}"#])
        .await;
    eventually("the approval shows up", async || {
        !home.ok(&["approvals"]).await.is_empty()
    })
    .await;
    let approval: Value = serde_json::from_str(&home.ok(&["approvals", "--json"]).await).unwrap();
    assert_eq!(
        (&approval["session_id"], &approval["title"]),
        (&json!(id), &json!("write x"))
    );
    home.ok(&["approve", &id]).await;
    assert_eq!(home.ok(&["send", "--wait", &id, "next"]).await, "echo: next");
    assert_eq!(home.read("x").unwrap(), "1");
    assert!(!home.rh(&["approve", &id]).await.status.success());
}

#[tokio::test]
async fn connect_speaks_json_rpc_on_stdio_including_batches() {
    let home = Home::new("").await;
    let id = home.ok(&["new"]).await;
    let mut command = home.command(&["connect", &id]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let batch =
        r#"[{"jsonrpc":"2.0","id":1,"method":"approval.list"},{"jsonrpc":"2.0","id":2,"method":"x"}]"#;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{batch}\n").as_bytes())
        .unwrap();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply[0], json!({"jsonrpc": "2.0", "id": 1, "result": []}));
    assert_eq!(reply[1]["error"]["code"], -32601);
}

#[tokio::test]
async fn a_project_config_counts_only_once_the_directory_is_trusted() {
    let home = Home::new("").await;
    home.write(".rholet/config.json", r#"{"model":"openai/project"}"#);
    let model = async || {
        home.json(&["call", &home.ok(&["new"]).await, "session.get"])
            .await["state"]
            .clone()
    };
    let state = model().await;
    assert_eq!(state["model"], "anthropic/test");
    assert!(state["notices"][0]["text"].as_str().unwrap().contains("rh trust"));
    home.ok(&["trust"]).await;
    assert_eq!(model().await["model"], "openai/project");
    assert!(home.ok(&["config", "show"]).await.contains("openai/project"));
    home.ok(&["trust", "--remove"]).await;
    assert_eq!(model().await["model"], "anthropic/test");
}

#[tokio::test]
async fn a_new_plugin_works_right_after_installing_it() {
    let home = Home::new("").await;
    home.ok(&["plugin", "new", "greeter"]).await;
    home.ok(&["plugin", "install", "greeter"]).await;
    assert_eq!(
        home.ok(&["run", r#"call greet {"name": "you"}"#]).await,
        "done: Hello, you!"
    );
    home.ok(&["plugin", "disable", "greeter"]).await;
    assert_eq!(
        home.ok(&["run", r#"call greet {"name": "you"}"#]).await,
        "done: there is no tool named greet"
    );
    let plugins = home.json(&["plugin", "list", "--json"]).await;
    let greeter = plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "greeter")
        .unwrap()
        .clone();
    assert_eq!(
        (&greeter["source"], &greeter["enabled"]),
        (&json!("installed"), &json!(false))
    );
    home.ok(&["plugin", "remove", "greeter"]).await;
    assert!(exists(home.project().join("greeter/index.ts")));
}

#[tokio::test]
async fn a_websocket_remote_needs_the_token_and_then_works_like_a_local_one() {
    use std::io::{BufRead, BufReader};
    let home = Home::new("").await;
    let mut server = home.command(&["serve", "--listen", "127.0.0.1:0"]);
    let mut server = Server(server.stdout(Stdio::piped()).spawn().unwrap());
    let mut url = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let url = url.trim();
    let token = home.ok(&["serve", "--print-token"]).await;

    let refused = home.rh(&["--remote", url, "--token", "wrong", "list"]).await;
    assert!(String::from_utf8_lossy(&refused.stderr).contains("401"));
    let remote = ["--remote", url, "--token", &token];
    let rh = |args: &[&str]| {
        [&remote[..], args]
            .concat()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let ok = async |args: &[&str]| {
        let args = rh(args);
        home.ok(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .await
    };
    let project = home.project();
    let id = ok(&["new", "-C", project.to_str().unwrap()]).await;
    assert_eq!(ok(&["run", "-s", &id, "over ws"]).await, "echo: over ws");
    drop(server);
    assert_eq!(
        home.ok(&["send", "--wait", &id, "without it"]).await,
        "echo: without it"
    );
    assert_eq!(
        fs::metadata(home.paths().token_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[tokio::test]
async fn an_ssh_remote_runs_rh_on_the_other_side() {
    let home = Home::new("").await;
    let bin = home.path("bin");
    fs::create_dir(&bin).unwrap();
    let ssh = "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\n\
               [ \"$1\" = me@there ] || { echo \"Could not resolve hostname $1\" >&2; exit 255; }\nshift\nexec \"$@\"\n";
    fs::write(bin.join("ssh"), ssh).unwrap();
    fs::set_permissions(bin.join("ssh"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = async |host: &str| {
        let mut command = home.command(&["--remote", host, "--remote-rh", RH, "run", "over ssh"]);
        command.env("PATH", &path);
        home.output(command).await
    };
    assert_eq!(
        String::from_utf8_lossy(&run("ssh://me@there").await.stdout),
        "echo: over ssh\n"
    );
    let failed = run("ssh://me@nowhere").await;
    assert!(String::from_utf8_lossy(&failed.stderr).contains("Could not resolve hostname"));
}
