mod common;

use common::*;
use rholet_protocol::Event;
use serde_json::json;
use std::{path::Path, process::Command};

struct Terminal {
    socket: std::path::PathBuf,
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
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("{text:?} is not in\n{}", self.tmux(&["capture-pane", "-p"]));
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

fn neovim() -> String {
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../editors/nvim");
    let plugin = std::fs::canonicalize(plugin).unwrap();
    format!(
        "nvim --clean --cmd 'set rtp+={}' -c 'runtime plugin/rholet.lua' -c 'lua require(\"rholet\").setup({{command={{\"{RH}\"}}}})'",
        plugin.display()
    )
}

#[tokio::test]
async fn the_tui_and_neovim_share_a_session_and_survive_each_other() {
    let home = Home::new("").await;
    let tui = Terminal::open(&home, "tui.sock", RH);
    tui.shows("idle").await;
    tui.type_line("hello from the tui");
    tui.shows("echo: hello from the tui").await;

    let nvim = Terminal::open(&home, "nvim.sock", &neovim());
    nvim.type_line(":Rholet");
    nvim.shows("echo: hello from the tui").await;
    nvim.type_line(r#":RholetSend call write {"path": "n.txt", "content": "from nvim"}"#);
    tui.shows("Allow this?").await;
    tui.shows("+from nvim").await;
    nvim.shows("[approval]").await;

    let sessions = home.json(&["list", "--json"]).await;
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let pid = tui.tmux(&["display-message", "-p", "#{pane_pid}"]);
    kill(pid.trim().parse().unwrap(), "KILL");
    nvim.type_line(":RholetApprove");
    nvim.shows("done: wrote n.txt").await;
    assert_eq!(home.read("n.txt").unwrap(), "from nvim");

    let tui = Terminal::open(&home, "tui2.sock", &format!("{RH} attach"));
    tui.shows("done: wrote n.txt").await;
    tui.type_line("/model");
    tui.shows("anthropic/test").await;
    tui.tmux(&["send-keys", "C-d"]);
    nvim.type_line(":RholetSend still here");
    nvim.shows("echo: still here").await;
    assert_eq!(home.json(&["list", "--json"]).await[0]["id"], json!(id));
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
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    tui.tmux(&["send-keys", "y"]);
    tui.shows("done: ok").await;

    tui.type_line("slow");
    tui.shows("word3").await;
    tui.tmux(&["send-keys", "Escape"]);
    client
        .until(|e| {
            matches!(
                e,
                Event::TurnFinished {
                    outcome: rholet_protocol::TurnOutcome::Cancelled,
                    ..
                }
            )
        })
        .await;
    tui.shows("(cancelled)").await;

    let before = home.pid(&id);
    kill(before, "KILL");
    eventually("the session came back", async || {
        rholet_store::lock::probe(&home.paths().lock_file(&id)).is_some_and(|live| live.pid != before)
    })
    .await;
    tui.shows("idle").await;
    tui.type_line("after the crash");
    tui.shows("echo: after the crash").await;

    home.ok(&["stop", id.as_str()]).await;
    tui.shows("the session was stopped").await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(home.json(&["list", "--json"]).await[0]["status"], "stopped");
    tui.tmux(&["send-keys", "r"]);
    tui.shows("idle").await;
}
