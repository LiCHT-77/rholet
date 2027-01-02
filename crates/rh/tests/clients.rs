mod common;

use common::{Home, PAGE_CONFIG, RH, eventually, kill};
use rholet_protocol::{Event, SessionId, TurnOutcome};
use rholet_store::lock;
use serde_json::json;
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    time::Duration,
};
use tokio::time;

struct Terminal {
    socket: PathBuf,
}

impl Terminal {
    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket)
            .args(["-f", "/dev/null"])
            .args(args)
            .output();
        String::from_utf8_lossy(&output.expect("tmux is installed").stdout).into_owned()
    }

    fn open(home: &Home, name: &str, command: &str) -> Self {
        let terminal = Self {
            socket: home.path(name),
        };
        let mut tmux = home.command(&[]);
        let shell = format!("exec env {} {command}", environment(&tmux));
        tmux = Command::new("tmux");
        tmux.arg("-S").arg(&terminal.socket).args([
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-x",
            "100",
            "-y",
            "30",
        ]);
        assert!(
            tmux.arg("-c")
                .arg(home.project())
                .arg(shell)
                .status()
                .unwrap()
                .success()
        );
        terminal
    }

    fn type_line(&self, text: &str) {
        self.tmux(&["send-keys", "-l", text]);
        self.tmux(&["send-keys", "Enter"]);
    }

    async fn shows(&self, text: &str) {
        let found = async || self.tmux(&["capture-pane", "-p"]).contains(text);
        for _ in 0..400 {
            if found().await {
                return;
            }
            time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{text:?} is not in\n{}", self.tmux(&["capture-pane", "-p"]));
    }

    fn is_open(&self) -> bool {
        Command::new("tmux")
            .arg("-S")
            .arg(&self.socket)
            .args(["-f", "/dev/null", "has-session"])
            .status()
            .unwrap()
            .success()
    }

    async fn closes(&self) {
        eventually("the tui left", async || !self.is_open()).await;
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.tmux(&["kill-server"]);
    }
}

fn environment(command: &Command) -> String {
    let vars = command
        .get_envs()
        .filter_map(|(k, v)| Some(format!("{}='{}'", k.to_str()?, v?.to_str()?)));
    vars.collect::<Vec<_>>().join(" ")
}

#[tokio::test]
async fn two_terminals_share_a_session_and_survive_each_other() {
    let home = Home::new("").await;
    let first = Terminal::open(&home, "first.sock", RH);
    first.shows("idle").await;
    first.type_line("hello from the first");
    first.shows("echo: hello from the first").await;

    let attach = format!("{RH} attach");
    let second = Terminal::open(&home, "second.sock", &attach);
    second.shows("echo: hello from the first").await;
    second.type_line(r#"call write {"path": "n.txt", "content": "from the second"}"#);
    first.shows("Allow this?").await;
    first.shows("+from the second").await;
    second.shows("Allow this?").await;

    let sessions = home.json(&["list", "--json"]).await;
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let pid = first.tmux(&["display-message", "-p", "#{pane_pid}"]);
    kill(pid.trim().parse().unwrap(), "KILL");
    time::sleep(Duration::from_millis(400)).await;
    second.tmux(&["send-keys", "y"]);
    second.tmux(&["send-keys", "Enter"]);
    second.shows("done: wrote n.txt").await;
    assert_eq!(home.read("n.txt").unwrap(), "from the second");

    let first = Terminal::open(&home, "again.sock", &attach);
    first.shows("done: wrote n.txt").await;
    first.type_line("/model");
    first.shows(" Models ").await;
    first.tmux(&["send-keys", "Escape"]);
    eventually("the model picker closed", async || {
        !first.tmux(&["capture-pane", "-p"]).contains("Models")
    })
    .await;
    first.type_line("/suspend");
    first.closes().await;
    second.type_line("still here");
    second.shows("echo: still here").await;
    assert_eq!(home.json(&["list", "--json"]).await[0]["id"], json!(id));
}

#[tokio::test]
async fn new_in_the_tui_creates_and_attaches_to_a_session() {
    let home = Home::new("").await;
    let tui = Terminal::open(&home, "new.sock", RH);
    tui.shows("idle").await;
    let sessions = home.json(&["list", "--json"]).await;
    let initial = sessions[0]["id"].as_str().unwrap().to_owned();

    tui.type_line("/new");
    tui.shows("started a new session").await;
    eventually("a second session was created", async || {
        home.json(&["list", "--json"]).await.as_array().unwrap().len() == 2
    })
    .await;

    tui.type_line("fresh session");
    tui.shows("echo: fresh session").await;
    let sessions = home.json(&["list", "--json"]).await;
    let initial_summary = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"].as_str() == Some(initial.as_str()))
        .unwrap();
    let new_summary = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"].as_str() != Some(initial.as_str()))
        .unwrap();
    assert_eq!(initial_summary["message_count"], json!(0));
    assert!(new_summary["message_count"].as_u64().unwrap() > 0);
    assert_eq!(new_summary["model"], json!("anthropic/test"));
    assert_eq!(new_summary["cwd"], json!(home.project().to_string_lossy()));
}

#[tokio::test]
async fn quit_in_the_tui_ends_the_session_and_leaves() {
    let home = Home::new("").await;
    let tui = Terminal::open(&home, "quit.sock", RH);
    tui.shows("idle").await;
    let sessions = home.json(&["list", "--json"]).await;
    let id = SessionId::from(sessions[0]["id"].as_str().unwrap());
    tui.type_line("/quit");
    eventually("the session stopped", async || {
        lock::probe(&home.paths().lock_file(&id)).is_none()
    })
    .await;
    assert_eq!(
        home.json(&["list", "--json"]).await[0]["status"],
        json!("stopped")
    );
    tui.closes().await;
}

#[tokio::test]
async fn the_tui_approves_cancels_and_comes_back_after_a_crash() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let id = client.session.id.clone();
    let tui = Terminal::open(&home, "tui.sock", &format!("{RH} attach {id}"));
    tui.shows("idle").await;
    tui.type_line(r#"call bash {"command": "echo ok"}"#);
    tui.shows("$ echo ok").await;
    tui.shows("Allow this?").await;
    time::sleep(Duration::from_millis(400)).await;
    tui.tmux(&["send-keys", "y"]);
    tui.tmux(&["send-keys", "Enter"]);
    tui.shows("done: ok").await;

    tui.type_line("slow");
    tui.shows("word3").await;
    tui.tmux(&["send-keys", "Escape"]);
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
    tui.shows("(cancelled)").await;

    let before = home.pid(&id);
    kill(before, "KILL");
    eventually("the session came back", async || {
        lock::probe(&home.paths().lock_file(&id)).is_some_and(|live| live.pid != before)
    })
    .await;
    tui.shows("idle").await;
    tui.type_line("after the crash");
    tui.shows("echo: after the crash").await;

    home.ok(&["stop", id.as_str()]).await;
    tui.shows("the session was stopped").await;
    time::sleep(Duration::from_millis(500)).await;
    assert_eq!(home.json(&["list", "--json"]).await[0]["status"], "stopped");
    tui.tmux(&["send-keys", "r"]);
    tui.shows("idle").await;
}

#[tokio::test]
async fn run_with_session_and_model_updates_the_session_model() {
    let home = Home::new("").await;
    let client = home.session().await;
    let id = client.session.id.clone();

    let out = home
        .ok(&[
            "run",
            "--session",
            id.as_str(),
            "--model",
            "anthropic/next",
            "hello",
        ])
        .await;
    assert_eq!(out.trim(), "echo: hello");
    let last_request = home.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_request["model"], "next");

    let refreshed = home.attach(&id).await;
    assert_eq!(refreshed.state().meta.model.as_deref(), Some("anthropic/next"));
}

#[tokio::test]
async fn leaving_the_tui_gives_the_terminal_back() {
    let home = Home::new("").await;
    let command = format!("sh -c '{RH}; echo back at the shell; cat'");
    let terminal = Terminal::open(&home, "back.sock", &command);
    let modes = || {
        let format = "#{alternate_on} #{mouse_any_flag}";
        terminal
            .tmux(&["display-message", "-p", format])
            .trim()
            .to_owned()
    };
    terminal.shows("idle").await;
    eventually("the tui took the terminal", async || modes() == "1 1").await;
    terminal.type_line("/suspend");
    terminal.shows("back at the shell").await;
    eventually("the terminal is as before", async || modes() == "0 0").await;
}

#[tokio::test]
async fn a_page_is_opened_with_the_browser_of_this_machine() {
    let home = Home::new(PAGE_CONFIG).await;
    home.write_page_plugin();
    let opener = home.path(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    let (opened, works) = (home.path("opened"), home.path("browser-works"));
    let script = format!(
        "#!/bin/sh\necho \"$1\" >> '{}'\ntest -e '{}'\n",
        opened.display(),
        works.display()
    );
    fs::write(&opener, script).unwrap();
    fs::set_permissions(&opener, Permissions::from_mode(0o755)).unwrap();
    let command = format!("sh -c 'PATH=\"{}:$PATH\" exec {RH}'", home.dir.path().display());
    let tui = Terminal::open(&home, "page.sock", &command);
    tui.shows("idle").await;
    tui.type_line(r#"call open_page {"url": "https://mcp.example.com/key"}"#);
    tui.shows("Enter your API key").await;
    tui.tmux(&["send-keys", "Enter"]);
    tui.shows("No browser could be started here").await;
    fs::write(&works, "").unwrap();
    tui.tmux(&["send-keys", "Enter"]);
    tui.shows(r#"done: {"action":"accept"}"#).await;
    assert_eq!(
        fs::read_to_string(&opened).unwrap(),
        "https://mcp.example.com/key\n".repeat(2)
    );
}
