use crate::{
    args::{OnApproval, Run, SessionOptions},
    print, read_text,
    sessions::{exit_code, send},
};
use anyhow::{Context, Result};
use rholet_client::{Endpoint, Live, Update};
use rholet_protocol::{
    Approval, Decision, DeltaKind, Event, NoticeLevel, SessionStatus,
    method::{ApprovalParams, CreateParams, PromptResult, session as methods},
};
use serde_json::{Value, json};
use std::{io::Write, process::ExitCode};

pub async fn run(
    endpoint: &Endpoint,
    args: Run,
    create: impl FnOnce(SessionOptions) -> Result<CreateParams>,
) -> Result<ExitCode> {
    let prompt = read_text(&args.prompt)?;
    let broker = endpoint.connect().await?;
    let (id, created) = match args.session {
        Some(session) => (session, false),
        None => (broker.create(create(args.new)?).await?.0, true),
    };
    let mut session = broker.attach(&id).await?;
    let mut live = Live::subscribe(&session.rpc).await?;
    let mut stdout = std::io::stdout();
    let mut line_open = false;

    let answer = async |approval: &Approval| -> Result<()> {
        let decision = match args.on_approval {
            OnApproval::Wait => {
                eprintln!(
                    "waiting for approval: {}\n  rh approve {id} {}",
                    approval.title, approval.id
                );
                return Ok(());
            }
            OnApproval::Allow => Decision::Allow,
            OnApproval::Deny => Decision::Deny,
        };
        let params = ApprovalParams {
            approval_id: approval.id.clone(),
            decision,
            reason: None,
        };
        // Another client may have been faster.
        let _ = session.rpc.call::<Value>(methods::APPROVAL_RESPOND, params).await;
        Ok(())
    };

    let sent = send(&session, prompt).await?;
    let outcome = if let PromptResult::Command { output, .. } = sent {
        print(output)?;
        None
    } else {
        loop {
            let notification = session
                .notifications
                .recv()
                .await
                .context("the connection closed")?;
            let event = match Update::read(notification)? {
                Some(Update::Event(event)) => event,
                Some(Update::Lagged) => {
                    live = Live::subscribe(&session.rpc).await?;
                    if live.0.status == SessionStatus::Idle {
                        break live.0.state.last_outcome;
                    }
                    continue;
                }
                Some(Update::Closed) => anyhow::bail!("the session was stopped"),
                None => continue,
            };
            live.apply(&event);
            if args.json {
                print(json!(event))?;
            }
            match event.event {
                Event::MessageDelta {
                    kind: DeltaKind::Text,
                    text,
                    ..
                } if !args.json => {
                    line_open = !text.ends_with('\n');
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                }
                Event::MessageFinished { .. } if !args.json && line_open => {
                    line_open = false;
                    print("")?;
                }
                Event::ToolStarted { run } if !args.json => eprintln!("[{}] {}", run.name, run.title),
                Event::Notice { notice } if !args.json && notice.level != NoticeLevel::Info => {
                    eprintln!("{}: {}", notice.source, notice.text);
                }
                Event::ApprovalRequested { approval } => answer(&approval).await?,
                Event::TurnFinished { outcome, .. } if live.0.status == SessionStatus::Idle => {
                    break Some(outcome);
                }
                _ => {}
            }
        }
    };
    if created {
        endpoint.connect().await?.stop(&id).await?;
    }
    exit_code(outcome)
}
