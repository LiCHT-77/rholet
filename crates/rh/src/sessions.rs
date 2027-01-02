use crate::args;
use crate::stdio;
use anyhow::{Context, Result, bail, ensure};
use rholet_client::{Endpoint, Live, RpcClient, SessionConnection, Update};
use rholet_protocol::{
    Approval, Block, HistoryPage, Role, SessionId, SessionStatus, Snapshot, ToolStatus, TurnOutcome,
    method::{
        CreateParams, Empty, HistoryParams, PromptParams, PromptResult, WaitParams, WaitResult,
        session as methods,
    },
    now_ms,
};
use serde_json::{Value, json};
use std::{
    env,
    path::{self, PathBuf},
    process::ExitCode,
};

const SHORT_ID: usize = 26;

fn age(ms: u64) -> String {
    let seconds = now_ms().saturating_sub(ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn status_name(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "idle",
        SessionStatus::Running => "running",
        SessionStatus::WaitingApproval => "approval",
        SessionStatus::WaitingInput => "input",
        SessionStatus::Failed => "failed",
        SessionStatus::Stopped => "stopped",
    }
}

fn session_cwd(cwd: Option<PathBuf>, remote: bool) -> Result<Option<String>> {
    let cwd = match cwd {
        None if remote => return Ok(None),
        None => env::current_dir()?,
        Some(cwd) if remote => cwd,
        Some(cwd) => path::absolute(cwd)?,
    };
    Ok(Some(
        cwd.to_str().context("the path is not valid UTF-8")?.to_owned(),
    ))
}

pub fn create_params(new: args::SessionOptions, remote: bool) -> Result<CreateParams> {
    Ok(CreateParams {
        cwd: session_cwd(new.cwd, remote)?,
        model: new.model,
        effort: new.effort,
        model_from_config: None,
        effort_from_config: None,
        title: new.title,
        parent: None,
    })
}

pub async fn start(endpoint: &Endpoint, params: CreateParams, prompt: &[String]) -> Result<()> {
    let text = match prompt {
        [] => None,
        words => Some(stdio::read_prompt(words)?),
    };
    let id = endpoint.connect().await?.create(params).await?;
    if let Some(text) = text {
        let session = endpoint.connect().await?.attach(id.as_str()).await?;
        send(&session, text).await?;
    }
    stdio::print(id)
}

pub async fn list(endpoint: &Endpoint, as_json: bool) -> Result<()> {
    let sessions = endpoint.connect().await?.list().await?;
    if as_json {
        return stdio::print(json!(sessions));
    }
    for s in sessions {
        let title = s.meta.title.as_deref().unwrap_or("-");
        let nested = if s.meta.parent.is_some() { "└ " } else { "" };
        stdio::print(format!(
            "{:SHORT_ID$}  {:<8}  {:>4}  {}  {nested}{title}",
            s.meta.id.as_str(),
            status_name(s.status),
            age(s.updated_at),
            s.meta.cwd,
        ))?;
    }
    Ok(())
}

pub async fn choose(endpoint: &Endpoint, session: Option<String>, remote: bool) -> Result<SessionId> {
    let broker = endpoint.connect().await?;
    if let Some(session) = session {
        return Ok(broker.attach(&session).await?.id);
    }
    let cwd = env::current_dir()?;
    let found = broker
        .list()
        .await?
        .into_iter()
        .find(|s| s.meta.parent.is_none() && (remote || cwd.as_os_str() == s.meta.cwd.as_str()));
    Ok(found
        .context("there is no session for this directory; start one with rh")?
        .meta
        .id)
}

pub async fn send(session: &SessionConnection, text: String) -> Result<PromptResult> {
    Ok(session
        .rpc
        .call(
            methods::PROMPT,
            PromptParams {
                text,
                images: Vec::new(),
            },
        )
        .await?)
}

pub fn exit_code(outcome: Option<TurnOutcome>) -> Result<ExitCode> {
    match outcome {
        None | Some(TurnOutcome::Completed) => Ok(ExitCode::SUCCESS),
        Some(TurnOutcome::Failed { error }) => bail!(error),
        Some(TurnOutcome::Incomplete { reason }) => bail!("the turn was incomplete: {reason}"),
        Some(TurnOutcome::Cancelled) => Ok(ExitCode::from(130)),
        Some(TurnOutcome::Interrupted) => bail!("the turn was interrupted"),
    }
}

pub async fn send_and_report(
    endpoint: &Endpoint,
    session: &str,
    text: String,
    wait: bool,
) -> Result<ExitCode> {
    let session = endpoint.connect().await?.attach(session).await?;
    let prompt_id = match send(&session, text).await? {
        PromptResult::Command { output, .. } => {
            stdio::print(output)?;
            return Ok(ExitCode::SUCCESS);
        }
        PromptResult::Queued { prompt_id } => prompt_id,
    };
    if !wait {
        return Ok(ExitCode::SUCCESS);
    }
    let WaitResult { outcome, text, .. } = session
        .rpc
        .call(
            methods::WAIT,
            WaitParams {
                prompt_id: Some(prompt_id),
            },
        )
        .await?;
    if let (Some(TurnOutcome::Completed), Some(text)) = (&outcome, text) {
        stdio::print_answer(&text)?;
    }
    exit_code(outcome)
}

/// Adds the older messages that the session left out of the snapshot for its size.
async fn with_history(rpc: &RpcClient, mut snapshot: Snapshot) -> Result<Snapshot> {
    while snapshot.has_history {
        let before = snapshot.history_before;
        let page: HistoryPage = rpc
            .call(methods::HISTORY, HistoryParams { before, limit: None })
            .await?;
        let state = &mut snapshot.state;
        state.messages.splice(0..0, page.messages);
        for run in page.tools {
            if !state.tools.iter().any(|existing| existing.call_id == run.call_id) {
                state.tools.push(run);
            }
        }
        snapshot.has_history = page.has_more;
        snapshot.history_before = page.next_before;
    }
    snapshot.history_before = None;
    Ok(snapshot)
}

pub async fn show(endpoint: &Endpoint, session: &str, as_json: bool) -> Result<()> {
    let session = endpoint.connect().await?.attach(session).await?;
    let snapshot = with_history(&session.rpc, session.rpc.call(methods::GET, Empty {}).await?).await?;
    if as_json {
        return stdio::print(json!(snapshot));
    }
    let state = snapshot.state;
    for message in &state.messages {
        stdio::print(match message.role {
            Role::User => "## User\n",
            Role::Assistant => "## Assistant\n",
        })?;
        for block in &message.blocks {
            match block {
                Block::Text { text } => stdio::print(format!("{text}\n"))?,
                Block::Image { media_type, .. } => stdio::print(format!("[{media_type}]\n"))?,
                Block::Thinking { .. } => {}
                Block::ToolCall { id, name, .. } => {
                    let Some(run) = state.tool(id) else { continue };
                    let mark = match run.status {
                        ToolStatus::Completed => "",
                        ToolStatus::Pending | ToolStatus::Running => " (running)",
                        ToolStatus::AwaitingApproval => " (waiting for approval)",
                        _ => " (failed)",
                    };
                    stdio::print(format!("[{name}] {}{mark}\n", run.title))?;
                }
            }
        }
    }
    Ok(())
}

pub async fn events(endpoint: &Endpoint, session: &str, snapshot: bool) -> Result<()> {
    let mut session = endpoint.connect().await?.attach(session).await?;
    loop {
        let live = Live::subscribe(&session.rpc).await?;
        if snapshot {
            stdio::print(json!({"type": "snapshot", "snapshot": live.0}))?;
        }
        loop {
            let notification = session
                .notifications
                .recv()
                .await
                .context("the connection closed")?;
            match Update::read(notification)? {
                Some(Update::Event(event)) => stdio::print(json!(event))?,
                Some(Update::Lagged) => {
                    stdio::print(json!({"type": "events.lagged"}))?;
                    break;
                }
                Some(Update::Closed) => return Ok(()),
                None => {}
            }
        }
    }
}

pub async fn approval(endpoint: &Endpoint, command: args::ApprovalCommand) -> Result<()> {
    match command {
        args::ApprovalCommand::Approvals { session, json } => {
            approvals(endpoint, session.as_deref(), json).await
        }
        args::ApprovalCommand::Approve { target, always } => {
            let decision = if always { "allow_always" } else { "allow" };
            respond(endpoint, target, decision, None).await
        }
        args::ApprovalCommand::Deny { target, reason } => respond(endpoint, target, "deny", reason).await,
    }
}

async fn approvals(endpoint: &Endpoint, session: Option<&str>, as_json: bool) -> Result<()> {
    let waiting: Vec<String> = match session {
        Some(session) => vec![session.to_owned()],
        None => {
            let sessions = endpoint.connect().await?.list().await?;
            let waiting = sessions
                .into_iter()
                .filter(|s| s.status == SessionStatus::WaitingApproval);
            waiting.map(|s| s.meta.id.0).collect()
        }
    };
    for session in waiting {
        let session = endpoint.connect().await?.attach(&session).await?;
        let approvals: Vec<Approval> = session.rpc.call(methods::APPROVAL_LIST, Empty {}).await?;
        for approval in approvals {
            if as_json {
                let mut value = json!(approval);
                value["session_id"] = json!(session.id);
                stdio::print(value)?;
            } else {
                stdio::print(format!("{}  {}  {}", session.id, approval.id, approval.title))?;
            }
        }
    }
    Ok(())
}

async fn respond(
    endpoint: &Endpoint,
    target: args::ApprovalTarget,
    decision: &str,
    reason: Option<String>,
) -> Result<()> {
    let session = endpoint.connect().await?.attach(&target.session).await?;
    let approval = match target.approval {
        Some(approval) => approval,
        None => {
            let open: Vec<Approval> = session.rpc.call(methods::APPROVAL_LIST, Empty {}).await?;
            ensure!(!open.is_empty(), "the session has no open approvals");
            ensure!(
                open.len() == 1,
                "the session has {} open approvals; name one of them",
                open.len()
            );
            open[0].id.to_string()
        }
    };
    let params = json!({"approval_id": approval, "decision": decision, "reason": reason});
    session
        .rpc
        .call::<Value>(methods::APPROVAL_RESPOND, params)
        .await?;
    Ok(())
}

pub async fn cancel(endpoint: &Endpoint, session: &str, all: bool) -> Result<()> {
    let session = endpoint.connect().await?.attach(session).await?;
    session
        .rpc
        .call::<Value>("session.cancel", json!({"clear_queue": all}))
        .await?;
    Ok(())
}

pub async fn call(endpoint: &Endpoint, session: &str, method: &str, params: &str) -> Result<()> {
    let params: Value = serde_json::from_str(params).context("the parameters are not JSON")?;
    let session = endpoint.connect().await?.attach(session).await?;
    stdio::print(session.rpc.call::<Value>(method, params).await?)
}

pub async fn stop(endpoint: &Endpoint, sessions: &[String]) -> Result<()> {
    let broker = endpoint.connect().await?;
    for session in sessions {
        broker.stop(session).await?;
    }
    Ok(())
}

pub async fn remove(endpoint: &Endpoint, sessions: &[String]) -> Result<()> {
    let broker = endpoint.connect().await?;
    for session in sessions {
        broker.delete(session).await?;
    }
    Ok(())
}
