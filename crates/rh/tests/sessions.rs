mod common;

use common::*;
use rholet_protocol::{Event, ExecStatus, SessionStatus, ToolStatus, TurnOutcome};
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test]
async fn a_turn_runs_on_after_the_last_client_left_and_a_new_one_sees_all_of_it() {
    let home = Home::new("").await;
    let mut first = home.session().await;
    let id = first.session.id.clone();
    first
        .prompt(r#"call bash {"command": "sleep 0.5; echo made > made.txt; cat made.txt"}"#)
        .await;
    first
        .until(|e| matches!(e, Event::ApprovalRequested { .. }))
        .await;
    let approval = first.state().approvals[0].id.clone();
    first
        .call(
            "approval.respond",
            json!({"approval_id": approval, "decision": "allow"}),
        )
        .await;
    drop(first);

    eventually("the command ran", async || home.read("made.txt").is_some()).await;
    let second = home.attach(&id).await;
    second.call("session.wait", json!({})).await;
    let state: rholet_protocol::Snapshot = second.session.rpc.call("session.get", json!({})).await.unwrap();
    assert_eq!(state.state.final_text().unwrap(), "done: made\n(exit code 0)");
    assert_eq!(
        state.state.title(),
        Some("call bash {\"command\": \"sleep 0.5; echo made > made.txt; cat ")
    );
}

#[tokio::test]
async fn clients_that_join_at_different_times_hold_the_same_state() {
    let home = Home::new("").await;
    let mut early = home.session().await;
    early.prompt("slow").await;
    for _ in 0..12 {
        early.until(|e| matches!(e, Event::MessageDelta { .. })).await;
    }
    let mut late = home.attach(&early.session.id.clone()).await;
    assert!(late.state().final_text().unwrap().starts_with("word0 word1 "));
    late.call("session.cancel", json!({})).await;
    early.until_idle().await;
    late.until_idle().await;
    assert_eq!(early.live.0, late.live.0);
    assert_eq!(late.state().last_outcome, Some(TurnOutcome::Cancelled));
    assert_eq!(late.live.0.status, SessionStatus::Idle);
    assert!(late.state().final_text().unwrap().contains("word5 "));
}

#[tokio::test]
async fn an_approval_survives_a_crash_and_the_turn_continues_with_the_answer() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client
        .prompt(r#"call bash {"command": "echo yes > crash.txt"}"#)
        .await;
    client
        .until(|e| matches!(e, Event::ApprovalRequested { .. }))
        .await;
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;

    let mut client = home.attach(&id).await;
    assert_eq!(client.live.0.status, SessionStatus::WaitingApproval);
    let approval = client.state().approvals[0].id.clone();
    assert_eq!(home.read("crash.txt"), None);
    client
        .call(
            "approval.respond",
            json!({"approval_id": approval, "decision": "allow"}),
        )
        .await;
    client.until_idle().await;
    assert_eq!(home.read("crash.txt").unwrap(), "yes\n");
    assert_eq!(client.state().last_outcome, Some(TurnOutcome::Completed));
    assert_eq!(client.state().tools.len(), 1);
}

#[tokio::test]
async fn an_approval_inside_a_script_does_not_outlive_a_crash() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client
        .prompt(r#"call codemode {"script": "return await tools.bash({command: 'echo yes > crash.txt'})"}"#)
        .await;
    client
        .until(|e| matches!(e, Event::ApprovalRequested { .. }))
        .await;
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;

    let mut client = home.attach(&id).await;
    assert_eq!(client.state().approvals, []);
    assert_eq!(client.state().last_outcome, Some(TurnOutcome::Interrupted));
    let unfinished = client
        .state()
        .tools
        .iter()
        .filter(|run| !run.status.is_finished());
    assert_eq!(unfinished.count(), 0);
    assert_eq!(home.read("crash.txt"), None);
    assert_eq!(client.ask("hello").await, "echo: hello");
}

#[tokio::test]
async fn a_journal_write_failure_is_visible_and_never_reaches_the_tool() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    const LIMIT_BLOCKS: usize = 2;
    const LIMIT_BYTES: usize = LIMIT_BLOCKS * 512;
    let broker = home
        .endpoint_with_file_size_limit(LIMIT_BLOCKS)
        .connect()
        .await
        .unwrap();
    let id = broker
        .create(rholet_protocol::method::CreateParams {
            cwd: Some(home.project().to_str().unwrap().to_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let session = broker.attach(id.as_str()).await.unwrap();

    // Pad the journal so the prompt itself fits, while the next turn-scoped write
    // crosses the exact byte limit. This keeps the failure point independent of the
    // small amount of startup history written before the test can interact.
    let prompt_event_len = 183;
    let empty_title_update_len = 66;
    let target_prompt_end = LIMIT_BYTES - 54;
    let current_len = std::fs::metadata(home.paths().journal_file(&id)).unwrap().len() as usize;
    let padding = (target_prompt_end - prompt_event_len).saturating_sub(current_len + empty_title_update_len);
    session
        .rpc
        .call::<Value>("session.update", json!({"title": "t".repeat(padding)}))
        .await
        .unwrap();

    session
        .rpc
        .call::<Value>(
            r#"session.prompt"#,
            json!({"text": r#"call write {"path": "x", "content": "1"}"#}),
        )
        .await
        .unwrap();
    let waited = tokio::time::timeout(
        Duration::from_secs(10),
        session.rpc.call::<Value>("session.wait", json!({})),
    )
    .await
    .expect("the failure does not hang the caller")
    .unwrap();
    assert_eq!(waited["outcome"]["type"], "failed");
    assert!(waited["outcome"]["error"].as_str().unwrap().contains("journal"));
    let snapshot = session.rpc.call::<Value>("session.get", json!({})).await.unwrap();
    assert_eq!(snapshot["status"], "failed");
    assert!(snapshot["state"]["persistence_error"].is_string());
    assert!(!exists(home.project().join("x")));
    eventually("the failure is visible to the CLI", async || {
        home.json(&["list", "--json"]).await[0]["status"] == "failed"
    })
    .await;
    let cancel = session
        .rpc
        .call::<Value>("session.cancel", json!({"clear_queue": true}))
        .await
        .unwrap_err();
    assert!(
        cancel.message.contains("journal is unusable"),
        "{}",
        cancel.message
    );

    home.ok(&["stop", id.as_str()]).await;
    let (_, events) = rholet_store::Journal::open(&home.paths().journal_file(&id)).unwrap();
    let persisted = rholet_store::journal::fold(&events).unwrap();
    assert_eq!(
        persisted.queue.len(),
        1,
        "the unconsumed prompt remains journaled"
    );
    assert!(
        persisted
            .messages
            .iter()
            .all(|m| m.role != rholet_protocol::Role::Assistant),
        "the assistant message that could not be saved is absent"
    );

    let restored = home.attach(&id).await;
    eventually("the journaled prompt resumes after restart", async || {
        exists(home.project().join("x"))
    })
    .await;
    let completed = restored.call("session.wait", json!({})).await;
    assert_eq!(completed["outcome"]["type"], "completed");
}

#[tokio::test]
async fn a_command_that_ends_after_a_journal_failure_is_reported_as_ended() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let broker = home.endpoint_with_file_size_limit(64).connect().await.unwrap();
    let id = broker
        .create(rholet_protocol::method::CreateParams {
            cwd: Some(home.project().to_str().unwrap().to_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut client = home.attach(&id).await;
    client
        .prompt(r#"call bash {"command": "until [ -e go ]; do sleep 0.02; done"}"#)
        .await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    let exec_id = client.state().execs[0].id.as_str().to_owned();
    client
        .error("session.update", json!({"title": "t".repeat(64 * 1024)}))
        .await;

    home.write("go", "");
    let waited = client
        .call("exec.wait", json!({"exec_id": exec_id, "timeout_ms": 5000}))
        .await;
    assert_eq!(waited["reason"], "exited");
    assert_eq!(waited["exec"]["exit_code"], 0);
}

#[tokio::test]
async fn durable_events_can_be_replayed_for_resynchronization() {
    let home = Home::new("{}").await;
    let mut client = home.session().await;
    assert_eq!(client.ask("one").await, "echo: one");

    let first = client.call("session.events", json!({"limit": 1})).await;
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["has_more"], true);
    let cursor = first["next_after"].as_str().unwrap().to_owned();

    let rest = client
        .call("session.events", json!({"after": cursor, "limit": 1000}))
        .await;
    let mut seqs = vec![first["events"][0]["seq"].as_u64().unwrap()];
    seqs.extend(
        rest["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["seq"].as_u64().unwrap()),
    );
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!seqs.windows(2).any(|pair| pair[0] == pair[1]));
    let types: Vec<_> = rest["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert!(types.contains(&"turn.finished"));
    assert!(types.contains(&"message.finished"));
    assert!(!types.contains(&"message.delta"));
}

#[tokio::test]
async fn prompts_are_correlated_with_the_turn_that_consumed_them() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let first = client.prompt("slow").await["prompt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .until(|e| matches!(e, Event::PromptDequeued { turn_id: Some(_), .. }))
        .await;
    let second = client.prompt("next").await["prompt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client.call("session.cancel", json!({"clear_queue": false})).await;
    client
        .until(|e| {
            matches!(
                e,
                Event::TurnFinished {
                    outcome: TurnOutcome::Cancelled,
                    ..
                }
            )
        })
        .await;
    client
        .until(|e| {
            matches!(
                e,
                Event::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )
        })
        .await;

    let users: Vec<_> = client
        .state()
        .messages
        .iter()
        .filter(|m| m.role == rholet_protocol::Role::User)
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].prompt_id.as_ref().unwrap().as_str(), first);
    assert_eq!(users[1].prompt_id.as_ref().unwrap().as_str(), second);
    let first_turn = users[0].turn_id.clone().unwrap();
    let second_turn = users[1].turn_id.clone().unwrap();
    assert_ne!(first_turn, second_turn);

    let first_wait = client.call("session.wait", json!({"prompt_id": first})).await;
    assert_eq!(first_wait["turn_id"], json!(first_turn.as_str()));
    assert_eq!(first_wait["outcome"]["type"], "cancelled");
    let second_wait = client.call("session.wait", json!({"prompt_id": second})).await;
    assert_eq!(second_wait["turn_id"], json!(second_turn.as_str()));
    assert_eq!(second_wait["outcome"]["type"], "completed");
    assert_eq!(second_wait["text"], "echo: next");
}

#[tokio::test]
async fn a_command_cut_off_by_a_crash_is_reported_and_not_repeated() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let client = home.session().await;
    let id = client.session.id.clone();
    client
        .prompt(r#"call bash {"command": "echo x >> count.txt; sleep 30"}"#)
        .await;
    eventually("the command started", async || home.read("count.txt").is_some()).await;
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;

    let mut client = home.attach(&id).await;
    assert_eq!(client.state().last_outcome, Some(TurnOutcome::Interrupted));
    assert_eq!(client.state().tools[0].status, ToolStatus::Interrupted);
    let lines: Vec<Value> = std::fs::read_to_string(home.paths().telemetry_file(&id))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let interrupted = lines
        .iter()
        .find(|line| line["name"] == "rholet.turn" && line["attributes"]["outcome"] == "interrupted")
        .expect("the recovered turn is recorded");
    assert_eq!(interrupted["attributes"]["recovered"], true);
    let request = lines
        .iter()
        .find(|line| line["name"] == "rholet.ai.request")
        .expect("the interrupted turn's model request");
    assert_eq!(interrupted["id"], request["parentId"]);
    assert_eq!(interrupted["traceId"], request["traceId"]);
    assert!(interrupted["startedMs"].as_f64().unwrap() <= request["startedMs"].as_f64().unwrap());
    assert!(interrupted["endedMs"].as_f64().unwrap() > interrupted["startedMs"].as_f64().unwrap());
    assert_eq!(client.ask("hello").await, "echo: hello");
    assert_eq!(home.read("count.txt").unwrap(), "x\n");
}

#[tokio::test]
async fn calls_that_never_started_before_a_crash_are_answered() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let client = home.session().await;
    let id = client.session.id.clone();
    client
        .prompt(r#"calls bash {"command": "echo x >> first.txt; sleep 30"} | bash {"command": "echo x >> second.txt"}"#)
        .await;
    eventually("the first command started", async || {
        home.read("first.txt").is_some()
    })
    .await;
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;

    let mut client = home.attach(&id).await;
    let statuses: Vec<_> = client.state().tools.iter().map(|run| run.status).collect();
    assert_eq!(statuses, [ToolStatus::Interrupted, ToolStatus::Interrupted]);
    assert_eq!(client.ask("hello").await, "echo: hello");
    let request = home.model.request(1).to_string();
    assert!(
        request.contains("the session process stopped while this ran"),
        "{request}"
    );
    assert!(
        request.contains("the session process stopped before this ran"),
        "{request}"
    );
    assert_eq!(home.read("second.txt"), None);
}

#[tokio::test]
async fn cancelling_compaction_records_an_aborted_model_request() {
    let home = Home::new(r#"{"plugins":{"context":{"config":{"max_tokens":300,"keep_tokens":20}}}}"#).await;
    let mut client = home.session().await;
    let first = format!("{}slow-summary", "x".repeat(180));
    assert_eq!(client.ask(&first).await, format!("echo: {first}"));
    client.prompt(&"y".repeat(900)).await;
    eventually("the compaction request started", async || {
        home.model.requests.lock().unwrap().iter().any(|request| {
            request["system"]
                .to_string()
                .contains("Summarize the conversation below")
        })
    })
    .await;

    client.call("session.cancel", json!({})).await;
    client.until_idle().await;
    let lines: Vec<Value> = std::fs::read_to_string(home.paths().telemetry_file(&client.session.id))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compaction = lines
        .iter()
        .filter(|line| line["name"] == "rholet.ai.request")
        .find(|span| span["attributes"]["stop"] == "aborted")
        .expect("an aborted compaction span");
    assert_eq!(compaction["status"]["status"], "ok");
    assert!(
        lines.iter().any(|line| {
            line["type"] == "metric"
                && line["name"] == "rholet.ai.request.duration"
                && line["context"]["spanId"] == compaction["id"]
        }),
        "the aborted request still records its duration"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line["status"]["error"]["name"] == "telemetry.abandoned"),
        "cancellation finishes spans instead of abandoning them"
    );
}

#[tokio::test]
async fn stopping_kills_running_commands_and_keeps_the_history() {
    let sleep = long_sleep(4711);
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    assert_eq!(client.ask("one").await, "echo: one");
    client
        .prompt(&r#"call bash {"command": "LONG_SLEEP"}"#.replace("LONG_SLEEP", &sleep))
        .await;
    eventually("the command started", async || is_running(&sleep)).await;
    home.ok(&["stop", id.as_str()]).await;
    assert!(!is_running(&sleep));
    assert_eq!(home.json(&["list", "--json"]).await[0]["status"], "stopped");
    assert!(home.ok(&["show", id.as_str()]).await.contains("echo: one"));
    home.ok(&["rm", id.as_str()]).await;
    assert_eq!(home.ok(&["list"]).await, "");
    assert!(!exists(home.paths().session_dir(&id)));
}

#[tokio::test]
async fn the_first_answer_to_an_approval_wins() {
    let home = Home::new("").await;
    let mut a = home.session().await;
    let b = home.attach(&a.session.id.clone()).await;
    a.prompt(r#"call write {"path": "w.txt", "content": "w"}"#).await;
    a.until(|e| matches!(e, Event::ApprovalRequested { .. })).await;
    let approval = a.state().approvals[0].id.clone();
    let deny = json!({"approval_id": approval, "decision": "deny", "reason": "not now"});
    b.call("approval.respond", deny).await;
    let late = a
        .error(
            "approval.respond",
            json!({"approval_id": approval, "decision": "allow"}),
        )
        .await;
    assert_eq!(late.code, -32001);
    a.until_idle().await;
    assert_eq!(
        a.state().final_text().unwrap(),
        "done: denied by the user: not now"
    );
    assert_eq!(home.read("w.txt"), None);
}

#[tokio::test]
async fn prompts_sent_during_a_turn_reach_the_model_in_that_turn() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    client.prompt(r#"call bash {"command": "sleep 0.4"}"#).await;
    client.until(|e| matches!(e, Event::ToolStarted { .. })).await;
    client.prompt("also this").await;
    client.until_idle().await;
    assert_eq!(client.state().final_text().unwrap(), "echo: also this");
    assert_eq!(home.model.count(), 2);
    let last = home.model.request(1)["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert_eq!(last["content"][1]["text"], "also this");
}

#[tokio::test]
async fn a_prompt_wakes_a_long_execution_without_stopping_it() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let started = std::time::Instant::now();
    client.prompt(r#"call bash {"command": "sleep 4"}"#).await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    client.prompt("use the partial output").await;
    client.until_idle().await;

    assert_eq!(
        client.state().final_text().unwrap(),
        "echo: use the partial output"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(client.state().execs[0].status, ExecStatus::Running);
    let exec_id = client.state().execs[0].id.as_str().to_owned();
    client.call("exec.stop", json!({"exec_id": exec_id})).await;
}

#[tokio::test]
async fn every_waiter_is_woken_when_an_execution_finishes() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client.prompt(r#"call bash {"command": "sleep 0.5"}"#).await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    let exec_id = client.state().execs[0].id.as_str().to_owned();
    let other = home.attach(&id).await;

    let params = || json!({"exec_id": exec_id, "timeout_ms": 2000});
    let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            client.call("exec.wait", params()),
            other.call("exec.wait", params())
        )
    })
    .await
    .expect("both waiters finish before their timeout");
    assert_eq!(first["reason"], "exited");
    assert_eq!(second["reason"], "exited");
}

#[tokio::test]
async fn a_timed_out_command_keeps_running_and_can_be_waited_for_later() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let answer = client
        .ask(
            r#"call bash {"command": "echo start; echo started > exec-progress.txt; sleep 1.2; echo finish; echo finished > exec-finished.txt", "timeout_seconds": 1}"#,
        )
        .await;
    assert!(answer.contains("start"));
    assert!(answer.contains("still running as exec"));
    let exec_id = answer
        .split("still running as exec ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .expect("the running result names its exec")
        .to_owned();
    assert_eq!(home.read("exec-finished.txt"), None);
    eventually("the command finished without being restarted", async || {
        home.read("exec-finished.txt").is_some()
    })
    .await;

    let finished = client
        .ask(&format!(
            r#"call exec {{"action":"wait","exec_id":"{exec_id}","timeout_seconds":5}}"#
        ))
        .await;
    assert!(finished.contains("finish"));
    assert!(!finished.contains("still running as exec"));
    assert_eq!(client.state().execs[0].status, ExecStatus::Exited);
}

#[tokio::test]
async fn background_children_stay_in_the_execution_and_stop_with_it() {
    let sleep = long_sleep(4716);
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let answer = client
        .ask(
            &r#"call bash {"command": "(sleep 0.3; echo bg-out; LONG_SLEEP) & echo $! > bg.pid; echo main-done", "timeout_seconds": 1}"#.replace("LONG_SLEEP", &sleep),
        )
        .await;
    assert!(answer.contains("main-done"));
    assert!(answer.contains("still running as exec"));
    let pid = home.read("bg.pid").unwrap();
    assert!(pid_is_live(&pid));
    let exec = client.state().execs[0].clone();
    eventually(
        "output from the background child still reached the log",
        async || std::fs::read_to_string(&exec.log_path).is_ok_and(|log| log.contains("bg-out")),
    )
    .await;

    client
        .call("exec.stop", json!({"exec_id": exec.id.as_str()}))
        .await;
    eventually("the background child stopped with the exec", async || {
        !pid_is_live(&pid)
    })
    .await;
}

#[tokio::test]
async fn cancelling_preserves_the_output_captured_before_the_stop() {
    let sleep = long_sleep(4715);
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    client
        .prompt(
            &r#"call bash {"command": "echo partial-before-cancel; LONG_SLEEP"}"#
                .replace("LONG_SLEEP", &sleep),
        )
        .await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    eventually("the first output reached the log", async || {
        let exec = &client.state().execs[0];
        std::fs::read_to_string(&exec.log_path).is_ok_and(|log| log.contains("partial-before-cancel"))
    })
    .await;
    client.call("session.cancel", json!({})).await;
    client.until_idle().await;

    let run = &client.state().tools[0];
    assert_eq!(run.status, ToolStatus::Cancelled);
    let text = run
        .content
        .iter()
        .filter_map(|block| match block {
            rholet_protocol::Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(text.contains("partial-before-cancel"), "{text}");
    eventually("the command died", async || !is_running(&sleep)).await;
}

#[tokio::test]
async fn output_written_before_a_session_crash_is_readable_after_recovery() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client
        .prompt(r#"call bash {"command": "echo before-crash; sleep 2"}"#)
        .await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    let exec = client.state().execs[0].clone();
    eventually("the output reached the log", async || {
        std::fs::read_to_string(&exec.log_path).is_ok_and(|log| log.contains("before-crash"))
    })
    .await;
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;

    let client = home.attach(&id).await;
    assert_eq!(client.state().execs[0].status, ExecStatus::Interrupted);
    let output = client
        .call(
            "exec.read",
            json!({"exec_id": exec.id.as_str(), "max_output": 4096}),
        )
        .await;
    assert!(output["text"].as_str().unwrap().contains("before-crash"));
}

#[tokio::test]
async fn output_read_while_a_character_is_half_written_stays_readable() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    client
        .prompt(
            r#"call bash {"command": "printf 'a\\343\\201'; until [ -e go ]; do sleep 0.02; done; printf '\\202b'"}"#,
        )
        .await;
    client.until(|e| matches!(e, Event::ExecStarted { .. })).await;
    let exec_id = client.state().execs[0].id.as_str().to_owned();

    let (mut text, mut offset) = (String::new(), 0);
    loop {
        let waited = client
            .call(
                "exec.wait",
                json!({"exec_id": exec_id, "offset": offset, "timeout_ms": 10_000}),
            )
            .await;
        let read = client
            .call("exec.read", json!({"exec_id": exec_id, "offset": offset}))
            .await;
        text.push_str(read["text"].as_str().unwrap());
        offset = read["next_offset"].as_u64().unwrap();
        home.write("go", "");
        if waited["reason"] != "output" {
            break;
        }
    }
    assert_eq!(text, "a\u{3042}b");
}

#[tokio::test]
async fn shortened_output_is_not_cut_inside_a_character() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    client
        .ask(r#"call bash {"command": "for i in $(seq 20); do printf '\\343\\201\\202'; done"}"#)
        .await;
    let exec = client.state().execs[0].clone();
    let output = client
        .call(
            "exec.read",
            json!({"exec_id": exec.id.as_str(), "max_output": 20}),
        )
        .await;
    assert_eq!(
        output["text"],
        format!(
            "\u{3042}\u{3042}\u{3042}\n(... 42 bytes omitted; the full output is in {} ...)\n\u{3042}\u{3042}\u{3042}",
            exec.log_path
        )
    );
}

#[tokio::test]
async fn cancelling_stops_the_command_and_leaves_a_usable_conversation() {
    let sleep = long_sleep(4712);
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    client
        .prompt(
            &r#"calls bash {"command": "LONG_SLEEP"} | bash {"command": "echo never > never.txt"}"#
                .replace("LONG_SLEEP", &sleep),
        )
        .await;
    eventually("the command started", async || is_running(&sleep)).await;
    client.call("session.cancel", json!({})).await;
    client.until_idle().await;
    assert_eq!(client.state().last_outcome, Some(TurnOutcome::Cancelled));
    eventually("the command died", async || !is_running(&sleep)).await;
    assert!(
        client
            .state()
            .tools
            .iter()
            .all(|t| t.status == ToolStatus::Cancelled)
    );
    assert_eq!(client.ask("next").await, "echo: next");
    assert_eq!(home.read("never.txt"), None);
}

#[tokio::test]
async fn a_client_that_never_reads_does_not_hold_up_the_others() {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let socket = home.paths().socket_file(&client.session.id);
    let mut stuck = UnixStream::connect(socket).await.unwrap();
    stuck
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.subscribe\"}\n")
        .await
        .unwrap();
    let noise = r#"call bash {"command": "for i in $(seq 40); do head -c 60000 /dev/zero|tr '\\0' x; sleep 0.05; done"}"#;
    let answer = tokio::time::timeout(Duration::from_secs(20), client.ask(noise))
        .await
        .unwrap();
    assert!(answer.contains("bytes omitted"));
    assert!(answer.contains("full output"));
    let started = std::time::Instant::now();
    client.call("session.get", json!({})).await;
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn a_client_that_reads_slowly_still_learns_that_the_session_was_stopped() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
    };
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    let mut slow = UnixStream::connect(home.paths().socket_file(&id)).await.unwrap();
    slow.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.subscribe\"}\n")
        .await
        .unwrap();
    client
        .ask(r#"call bash {"command": "for i in $(seq 20); do head -c 60000 /dev/zero|tr '\\0' x; sleep 0.05; done"}"#)
        .await;

    let mut received = String::new();
    let stop = ["stop", id.as_str()];
    tokio::join!(home.ok(&stop), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        slow.read_to_string(&mut received).await.unwrap();
    });
    let last: Value = serde_json::from_str(received.lines().last().unwrap()).unwrap();
    assert_eq!(last["method"], "session.closed");
}

#[tokio::test]
async fn a_stopped_session_starts_again_while_a_client_of_the_old_process_does_not_read() {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    let socket = home.paths().socket_file(&id);
    let mut stuck = UnixStream::connect(&socket).await.unwrap();
    stuck
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.subscribe\"}\n")
        .await
        .unwrap();
    client
        .ask(r#"call bash {"command": "for i in $(seq 20); do head -c 60000 /dev/zero|tr '\\0' x; sleep 0.05; done"}"#)
        .await;

    kill(home.pid(&id), "TERM");
    eventually("the session stopped listening", async || !exists(&socket)).await;
    let mut again = home.attach(&id).await;
    assert_eq!(again.ask("hi").await, "echo: hi");
}

#[tokio::test]
async fn json_rpc_errors_and_discovery_follow_the_specification() {
    let home = Home::new("").await;
    let client = home.session().await;
    assert_eq!(client.error("no.such", json!({})).await.code, -32601);
    assert_eq!(
        client.error("session.prompt", json!({"txet": "x"})).await.code,
        -32602
    );
    assert_eq!(
        client.error("session.prompt", json!({"text": " "})).await.code,
        -32602
    );
    assert_eq!(
        client
            .error("session.update", json!({"model": "nope"}))
            .await
            .code,
        -32602
    );
    let methods = client.call("rpc.discover", json!({})).await["methods"].clone();
    assert!(methods.as_array().unwrap().contains(&json!("session.subscribe")));
    assert!(home.broker().await.attach("zzz").await.is_err());
}

#[tokio::test]
async fn the_list_is_as_current_as_the_sessions() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let broker = home.broker().await;
    let status = async || broker.list().await.unwrap()[0].status;
    for _ in 0..3 {
        client.ask("hi").await;
        assert_eq!(status().await, SessionStatus::Idle);
        client.prompt(r#"call write {"path": "x", "content": "1"}"#).await;
        client
            .until(|e| matches!(e, Event::ApprovalRequested { .. }))
            .await;
        assert_eq!(status().await, SessionStatus::WaitingApproval);
        client.call("session.cancel", json!({})).await;
        client.until_idle().await;
    }
}

#[tokio::test]
async fn a_turn_ended_by_a_stop_is_recorded_once_and_as_interrupted() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client.prompt("slow").await;
    client.until(|e| matches!(e, Event::MessageDelta { .. })).await;
    home.ok(&["stop", id.as_str()]).await;
    home.attach(&id).await;

    let records: Vec<Value> = std::fs::read_to_string(home.paths().telemetry_file(&id))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let spans = |name: &str| records.iter().filter(|r| r["name"] == name).collect::<Vec<_>>();
    let (turns, requests) = (spans("rholet.turn"), spans("rholet.ai.request"));
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0]["attributes"]["outcome"], "interrupted");
    assert_eq!(requests[0]["parentId"], turns[0]["id"]);
}

#[tokio::test]
async fn model_turn_and_tool_telemetry_are_recorded_without_content() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#).await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    client
        .ask(r#"call write {"path": "telemetry.txt", "content": "secret telemetry content"}"#)
        .await;

    let path = home.paths().telemetry_file(&id);
    eventually("the turn telemetry settles", async || {
        std::fs::read_to_string(&path).is_ok_and(|text| text.contains("\"name\":\"rholet.turn\""))
    })
    .await;
    let raw = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let spans: Vec<_> = lines.iter().filter(|line| line["type"] == "span").collect();
    let turn = spans
        .iter()
        .find(|span| span["name"] == "rholet.turn")
        .expect("a turn span");
    assert_eq!(turn["attributes"]["outcome"], "completed");
    assert_eq!(turn["status"]["status"], "ok");

    let requests: Vec<_> = spans
        .iter()
        .filter(|span| span["name"] == "rholet.ai.request")
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|span| span["parentId"] == turn["id"] && span["traceId"] == turn["traceId"])
    );
    assert!(requests.iter().all(|span| {
        span["attributes"]["provider"] == "anthropic"
            && span["attributes"]["api"] == "anthropic-messages"
            && span["attributes"]["model"] == "test"
    }));
    assert_eq!(requests[0]["attributes"]["stop"], "toolUse");
    assert_eq!(requests[1]["attributes"]["stop"], "stop");
    assert_eq!(requests[0]["attributes"]["response.id"], "msg_test");
    assert_eq!(requests[0]["attributes"]["usage.input"], 10);
    assert_eq!(requests[0]["attributes"]["usage.output"], 7);
    assert!(requests.iter().all(|span| {
        span["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["name"] == "rholet.ai.first_chunk")
    }));
    assert!(
        requests[0]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["name"] == "rholet.ai.block" && event["attributes"]["type"] == "tool_call")
    );

    let tool = spans
        .iter()
        .find(|span| span["name"] == "rholet.tool")
        .expect("a tool span");
    assert_eq!(tool["parentId"], turn["id"]);
    assert_eq!(tool["attributes"]["tool"], "write");
    assert_eq!(tool["attributes"]["status"], "completed");
    assert!(tool["attributes"]["output.chars"].as_u64().unwrap() > 0);

    let metrics: Vec<_> = lines.iter().filter(|line| line["type"] == "metric").collect();
    for name in [
        "rholet.ai.request.duration",
        "rholet.ai.first_chunk.duration",
        "rholet.ai.tokens",
    ] {
        assert!(
            metrics.iter().any(|metric| metric["name"] == name),
            "missing {name}"
        );
    }
    assert!(!raw.contains("secret telemetry content"));
    assert!(!raw.contains("telemetry.txt"));
}
