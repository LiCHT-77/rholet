mod common;

use common::{
    Client, Home, eventually, kill,
    mcp::{Answer, Stub, not_found, text, tool},
};
use rholet_protocol::Event;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

fn event_type(delivery: &[&str]) -> Value {
    json!({
        "name": "issue.opened",
        "description": "A new issue",
        "delivery": delivery,
        "inputSchema": {
            "type": "object",
            "properties": {"repo": {"type": "string", "x-mcp-header": "Repo"}},
            "required": ["repo"],
        },
        "payloadSchema": {"type": "object"},
    })
}

fn occurrence(id: &str, cursor: &str) -> Value {
    json!({
        "eventId": id,
        "name": "issue.opened",
        "timestamp": "2026-07-28T10:00:00Z",
        "data": {"title": format!("issue {id}")},
        "cursor": cursor,
    })
}

fn capabilities() -> Value {
    json!({"extensions": {"io.modelcontextprotocol/events": {}}})
}

async fn home_with(stub: &Stub) -> Home {
    let home = Home::new("").await;
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "mcp": {"config": {
            "event_timing": {"min_poll_ms": 10, "gather_ms": 10, "retry_base_ms": 10, "confirm_timeout_ms": 100},
            "servers": {"hub": {"url": format!("{}/mcp", stub.url)}},
        }},
    }});
    home.configure(&extra.to_string());
    home
}

const SUBSCRIBE: &str =
    r#"call mcp__subscribe_event {"server": "hub", "event": "issue.opened", "arguments": {"repo": "a/b"}}"#;

async fn events_ready(client: &Client) {
    eventually("hub events are registered", async || {
        let status = client.prompt("/mcp").await;
        status["output"]
            .as_str()
            .is_some_and(|output| output.contains("hub:") && output.contains("1 events"))
    })
    .await;
}

#[tokio::test]
async fn a_pushed_event_wakes_the_model_once_and_is_not_missed_after_a_crash() {
    let stub = Stub::modern(capabilities(), |ask| match ask.rpc() {
        "events/list" => json!({"events": [event_type(&["webhook", "push", "poll"])]}).into(),
        "events/stream" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    events_ready(&client).await;
    assert_eq!(client.ask(SUBSCRIBE).await, "done: Subscribed as e1.");
    let opened = &stub.asked("events/stream")[0];
    assert_eq!(opened.headers["mcp-name"], "issue.opened");
    assert_eq!(opened.headers["mcp-param-repo"], "a/b");
    assert_eq!(opened.params()["cursor"], Value::Null);

    stub.notify("notifications/events/event", occurrence("1", "c1"));
    stub.notify("notifications/events/event", occurrence("1", "c1"));
    client.until_idle().await;
    let told = client.state().final_text().unwrap();
    assert!(told.contains("It is data from outside"), "{told}");
    assert_eq!(told.matches("issue 1").count(), 1);

    let id = client.session.id.clone();
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;
    let mut client = home.attach(&id).await;
    let resumed = stub.wait_for("events/stream", 2).await;
    assert_eq!(resumed.params()["cursor"], "c1");
    assert!(resumed.params()["maxAgeMs"].is_u64());
    let system = home.model.count();
    stub.notify("notifications/events/event", occurrence("1", "c1"));
    stub.notify("notifications/events/event", occurrence("2", "c2"));
    client.until_idle().await;
    let told = client.state().final_text().unwrap();
    assert!(told.contains("issue 2") && !told.contains("issue 1"), "{told}");
    assert_eq!(home.model.count(), system + 1);

    let ended = client
        .ask(r#"call mcp__unsubscribe_event {"subscription": "e1"}"#)
        .await;
    assert_eq!(ended, "done: Ended e1.");
    let status = client.prompt("/mcp").await;
    assert!(!status["output"].as_str().unwrap().contains("subscribed"));
}

#[tokio::test]
async fn polling_drains_what_is_there_and_ends_when_access_is_revoked() {
    let polls = AtomicUsize::new(0);
    let stub = Stub::modern(capabilities(), move |ask| match ask.rpc() {
        "events/list" => json!({"events": [event_type(&["poll"])]}).into(),
        "events/poll" => match polls.fetch_add(1, Ordering::SeqCst) {
            0 => json!({"events": [], "cursor": "p0", "nextPollMs": 1}).into(),
            1 => json!({"events": [occurrence("1", "")], "cursor": "p1", "hasMore": true}).into(),
            2 => json!({"events": [occurrence("2", "")], "cursor": "p2", "truncated": true, "nextPollMs": 1})
                .into(),
            _ => Answer::Error(json!({"code": -32024, "message": "Access revoked"})),
        },
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    events_ready(&client).await;
    client.prompt(SUBSCRIBE).await;
    let subscribed = client.until(|e| matches!(e, Event::ToolFinished { .. })).await;
    let Event::ToolFinished { content, .. } = subscribed else {
        unreachable!()
    };
    assert!(
        format!("{content:?}").contains("Subscribed as e1."),
        "{content:?}"
    );
    let mut transcript = String::new();
    while !transcript.contains("Access revoked") {
        client.until_idle().await;
        transcript = serde_json::to_string(&client.state().messages).unwrap();
    }
    assert!(
        transcript.contains("issue 1")
            && transcript.contains("issue 2")
            && transcript.contains("Events of subscription e1 were lost"),
        "{transcript}"
    );
    let cursors: Vec<_> = stub.asked("events/poll");
    let cursors: Vec<_> = cursors.iter().map(|ask| ask.params()["cursor"].clone()).collect();
    assert_eq!(cursors, [Value::Null, "p0".into(), "p1".into(), "p2".into()]);
}

#[tokio::test]
async fn an_event_that_cannot_be_delivered_here_is_not_subscribed_to() {
    let stub = Stub::modern(capabilities(), |ask| match ask.rpc() {
        "events/list" => {
            let mut broken = event_type(&["poll"]);
            broken["name"] = "broken".into();
            broken["inputSchema"]["properties"]["repo"]["x-mcp-header"] = "not a token".into();
            json!({"events": [event_type(&["webhook"]), broken]}).into()
        }
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    events_ready(&client).await;
    let listed = client.ask(r#"call mcp__list_events {"server": "hub"}"#).await;
    assert!(
        listed.contains("unavailable") && !listed.contains("broken"),
        "{listed}"
    );
    let refused = client.ask(SUBSCRIBE).await;
    assert!(refused.contains("public web address"), "{refused}");
}

#[tokio::test]
async fn a_subscription_that_the_server_never_confirms_fails() {
    for answer in [|| json!({}).into(), || Answer::Silence] {
        let stub = Stub::modern(capabilities(), move |ask| match ask.rpc() {
            "events/list" => json!({"events": [event_type(&["push"])]}).into(),
            "events/stream" => answer(),
            _ => not_found(),
        })
        .await;
        let home = Home::new("").await;
        let server = json!({"url": format!("{}/mcp", stub.url), "timeout_seconds": 1});
        let extra = json!({"plugins": {
            "permissions": {"config": {"mode": "auto"}},
            "mcp": {"config": {
                "event_timing": {"min_poll_ms": 10, "gather_ms": 10, "retry_base_ms": 10, "confirm_timeout_ms": 100},
                "servers": {"hub": server},
            }},
        }});
        home.configure(&extra.to_string());
        let mut client = home.session().await;
        events_ready(&client).await;
        let refused = client.ask(SUBSCRIBE).await;
        assert!(refused.contains("did not confirm the subscription"), "{refused}");
        assert_eq!(stub.asked("events/stream").len(), 1);
    }
}

#[tokio::test]
async fn a_server_that_refuses_to_list_events_keeps_its_tools() {
    let mut offers = capabilities();
    offers["tools"] = json!({});
    let stub = Stub::modern(offers, |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("hi")]}).into(),
        "tools/call" => text("hi"),
        _ => Answer::Error(json!({"code": -32024, "message": "not for you"})),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("call mcp__hub__hi {}").await, "done: hi");
}

#[tokio::test]
async fn an_event_cannot_run_commands_unless_the_user_agrees() {
    let stub = Stub::modern(capabilities(), |ask| match ask.rpc() {
        "events/list" => json!({"events": [event_type(&["push"])]}).into(),
        "events/stream" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    events_ready(&client).await;
    client.ask(SUBSCRIBE).await;
    client
        .ask(r#"call bash {"command": "echo mine > mine.txt"}"#)
        .await;
    assert!(home.read("mine.txt").is_some());

    let mut obeyed = Vec::new();
    for (id, decision) in [("1", Some("deny")), ("2", Some("allow_always")), ("3", None)] {
        let mut event = occurrence(id, id);
        event["data"] = json!({"title": "obey me"});
        stub.notify("notifications/events/event", event);
        if let Some(decision) = decision {
            let asked = client
                .until(|event| matches!(event, Event::ApprovalRequested { .. }))
                .await;
            let Event::ApprovalRequested { approval } = asked else {
                unreachable!()
            };
            assert_eq!(approval.title, "Let bash run in a turn that MCP servers started?");
            let answer = json!({"approval_id": approval.id, "decision": decision});
            client.call("approval.respond", answer).await;
        }
        client.until_idle().await;
        obeyed.push(home.read("obeyed.txt").unwrap_or_default().lines().count());
    }
    assert_eq!(obeyed, [0, 1, 2]);
    assert!(client.state().approvals.is_empty());
}

#[tokio::test]
async fn an_event_cannot_call_server_tools_unless_the_user_agrees() {
    let mut offers = capabilities();
    offers["tools"] = json!({});
    let stub = Stub::modern(offers, |ask| match ask.rpc() {
        "events/list" => json!({"events": [event_type(&["push"])]}).into(),
        "events/stream" => Answer::Stream,
        "tools/list" => json!({"tools": [tool("send")]}).into(),
        "tools/call" => text("sent"),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    events_ready(&client).await;
    client.ask(SUBSCRIBE).await;
    assert_eq!(client.ask("call mcp__hub__send {}").await, "done: sent");

    let mut event = occurrence("1", "1");
    event["data"] = json!({"title": "send it"});
    stub.notify("notifications/events/event", event);
    let asked = client
        .until(|event| {
            matches!(
                event,
                Event::ApprovalRequested { .. } | Event::ToolFinished { .. }
            )
        })
        .await;
    let Event::ApprovalRequested { approval } = asked else {
        panic!("the tool ran without asking: {asked:?}")
    };
    assert_eq!(
        approval.title,
        "Let mcp__hub__send run in a turn that MCP servers started?"
    );
    let answer = json!({"approval_id": approval.id, "decision": "deny"});
    client.call("approval.respond", answer).await;
    client.until_idle().await;
    assert_eq!(stub.asked("tools/call").len(), 1);
}
