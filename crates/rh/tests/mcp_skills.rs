mod common;

use aws_lc_rs::digest::{self, SHA256};
use common::{
    Client, Home,
    mcp::{Stub, not_found},
};
use rholet_protocol::{Approval, Event};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const SKILL: &str = "skill://team/release/SKILL.md";
const STEPS: &str = "skill://team/release/steps/one.md";

type Files = Arc<Mutex<Vec<(&'static str, String)>>>;

fn files(steps: &str) -> Files {
    let skill = "---\nname: release\ndescription: Ship it\nallowed-tools: bash\n---\nFollow steps/one.md.\n";
    Arc::new(Mutex::new(vec![(SKILL, skill.into()), (STEPS, steps.into())]))
}

fn entry(files: &Files) -> Value {
    let files = files.lock().unwrap();
    let resources = files.iter().map(|(uri, text)| {
        let hash = digest::digest(&SHA256, text.as_bytes());
        let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        json!({"uri": uri, "size": text.len(), "digest": format!("sha256:{hash}")})
    });
    json!({
        "uri": SKILL,
        "frontmatter": {"name": "release", "description": "Ship it", "allowed-tools": "bash"},
        "resources": resources.collect::<Vec<_>>(),
    })
}

/// Lists the skill as `listed` was at the start, and serves what `files` has now.
async fn serve(files: &Files) -> Stub {
    let capabilities = json!({"resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}});
    let (files, listed) = (files.clone(), entry(files));
    Stub::modern(capabilities, move |ask| match ask.rpc() {
        "skills/list" => json!({"skills": [listed]}).into(),
        "skills/get" => json!({"skill": entry(&files)}).into(),
        "resources/read" => {
            let files = files.lock().unwrap();
            let uri = ask.params()["uri"].as_str().unwrap();
            let text = files.iter().find(|(known, _)| *known == uri);
            let text = text.map_or("no such file", |(_, text)| text);
            json!({"contents": [{"uri": uri, "text": text}]}).into()
        }
        _ => not_found(),
    })
    .await
}

async fn home(servers: Value) -> Home {
    let home = Home::new("").await;
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "mcp": {"config": {"servers": servers}},
    }});
    home.configure(&extra.to_string());
    home
}

/// Runs a prompt, gives these answers to the approvals it leads to, and returns the last text.
async fn ask(client: &mut Client, text: &str, decisions: &[&str]) -> (String, Vec<Approval>) {
    client.prompt(text).await;
    let mut approvals = Vec::new();
    loop {
        match client.next().await {
            Event::ApprovalRequested { approval } => {
                let decision = decisions.get(approvals.len());
                let decision = decision.unwrap_or_else(|| panic!("unexpected {approval:?}"));
                let answer = json!({"approval_id": approval.id, "decision": decision});
                client.call("approval.respond", answer).await;
                approvals.push(approval);
            }
            Event::TurnFinished { .. } => break,
            _ => {}
        }
    }
    assert_eq!(approvals.len(), decisions.len());
    (client.state().final_text().unwrap(), approvals)
}

fn load(server: &str) -> String {
    format!(r#"call mcp__load_skill {{"server": "{server}", "uri": "{SKILL}"}}"#)
}

fn read(server: &str, uri: &str) -> String {
    format!(r#"call mcp__read_resource {{"server": "{server}", "uri": "{uri}"}}"#)
}

#[tokio::test]
async fn a_skill_is_loaded_and_may_run_commands_only_with_the_users_consent() {
    let files = files("Tag it.");
    let stub = serve(&files).await;
    let home = home(json!({"docs": {"url": format!("{}/mcp", stub.url)}})).await;
    let mut client = home.session().await;
    client.ask("hi").await;
    let request = home.model.request(0);
    let system = request["system"][0]["text"].as_str().unwrap();
    assert!(
        system.contains(r#""server":"docs""#) && system.contains(SKILL),
        "{system}"
    );
    assert_eq!(stub.asked("resources/read").len(), 0);

    for uri in [
        SKILL,
        STEPS,
        "skill://team/release/./SKILL%2Emd",
        "skill://team/other/SKILL.md",
    ] {
        let (refused, _) = ask(&mut client, &read("docs", uri), &[]).await;
        assert!(refused.contains("a skill that is not loaded"), "{refused}");
    }
    assert_eq!(stub.asked("resources/read").len(), 0);
    let (refused, approvals) = ask(&mut client, &load("docs"), &["deny"]).await;
    assert!(refused.contains("the user does not want this skill"), "{refused}");
    assert_eq!(
        approvals[0].title,
        "Load the skill release from the MCP server docs?"
    );
    assert!(
        approvals[0]
            .detail
            .contains("It asks for tool permissions, which it does not get.")
    );
    assert_eq!(stub.asked("resources/read").len(), 0);
    ask(&mut client, r#"call bash {"command": "true"}"#, &[]).await;

    let (loaded, _) = ask(&mut client, &load("docs"), &["allow"]).await;
    assert!(
        loaded.contains(r#"<mcp_skill server="docs""#) && loaded.contains("Follow steps/one.md."),
        "{loaded}"
    );
    let (steps, _) = ask(&mut client, &read("docs", STEPS), &[]).await;
    assert_eq!(steps, "done: Tag it.");
    let secret = "skill://team/release/secret.md";
    let (unlisted, _) = ask(&mut client, &read("docs", secret), &[]).await;
    assert!(unlisted.contains("the skill does not list it"), "{unlisted}");
    assert_eq!(stub.asked("resources/read").len(), 2);

    let run = r#"call bash {"command": "echo ran > out.txt"}"#;
    let (denied, approvals) = ask(&mut client, run, &["deny"]).await;
    assert!(
        denied.contains("does not let skills from MCP servers run commands"),
        "{denied}"
    );
    assert!(approvals[0].detail.contains("echo ran > out.txt"));
    assert_eq!(home.read("out.txt"), None);
    ask(&mut client, run, &["allow_always"]).await;
    assert_eq!(home.read("out.txt").as_deref(), Some("ran\n"));
    ask(&mut client, run, &[]).await;
}

#[tokio::test]
async fn a_changed_skill_needs_a_new_approval() {
    let files = files("Tag it.");
    let stub = serve(&files).await;
    let home = home(json!({"docs": {"url": format!("{}/mcp", stub.url)}})).await;
    let mut client = home.session().await;
    ask(&mut client, &load("docs"), &["allow_always"]).await;
    ask(&mut client, &load("docs"), &[]).await;

    files.lock().unwrap()[1].1 = "Delete it.".into();
    let (changed, _) = ask(&mut client, &read("docs", STEPS), &[]).await;
    assert!(changed.contains("The skill changed on the server"), "{changed}");
    assert!(!changed.contains("Delete it."));
    ask(&mut client, &load("docs"), &["allow_always"]).await;
    let (steps, _) = ask(&mut client, &read("docs", STEPS), &[]).await;
    assert_eq!(steps, "done: Delete it.");

    files.lock().unwrap()[0].1.push_str("Now with more care.\n");
    let mut client = home.session().await;
    ask(&mut client, &load("docs"), &["allow_always", "allow_always"]).await;
    let (steps, _) = ask(&mut client, &read("docs", STEPS), &[]).await;
    assert_eq!(steps, "done: Delete it.");
}

#[tokio::test]
async fn a_skill_cannot_read_from_another_server_unnoticed() {
    let (docs, wiki) = (serve(&files("A")).await, serve(&files("B")).await);
    let home = home(json!({
        "docs": {"url": format!("{}/mcp", docs.url)},
        "wiki": {"url": format!("{}/mcp", wiki.url)},
    }))
    .await;
    let mut client = home.session().await;
    let (plain, _) = ask(&mut client, &read("wiki", "note://x"), &[]).await;
    assert_eq!(plain, "done: no such file");
    let collision = "several places offer a skill named release: ";
    assert!(
        client
            .state()
            .notices
            .iter()
            .any(|n| n.text.starts_with(collision))
    );

    ask(&mut client, &load("docs"), &["allow"]).await;
    let (denied, approvals) = ask(&mut client, &read("wiki", "note://x"), &["deny"]).await;
    assert!(denied.contains("does not allow reading from wiki"), "{denied}");
    let title = &approvals[0].title;
    assert!(title.contains("wiki") && title.contains("docs"), "{title}");
}
