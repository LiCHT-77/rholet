use crate::{
    args::{OnApproval, Run, SessionOptions},
    print, print_answer, read_text,
    sessions::{exit_code, send},
};
use anyhow::{Context, Result, bail};
use rholet_client::{Endpoint, Live, SessionConnection, Update};
use rholet_protocol::{
    Approval, Decision, Elicitation, ElicitationAction, ElicitationMode, Event, ExecStatus, NoticeLevel,
    SessionStatus, TurnOutcome,
    method::{
        ApprovalParams, CreateParams, ElicitationParams, PromptResult, WaitParams, WaitResult,
        session as methods,
    },
};
use serde_json::{Value, json};
use std::process::ExitCode;

async fn stop_created_session(endpoint: &Endpoint, session: &SessionConnection, id: &str) -> Result<()> {
    let snapshot: rholet_protocol::Snapshot = session.rpc.call(methods::GET, json!({})).await?;
    if snapshot
        .state
        .execs
        .iter()
        .any(|exec| exec.status == ExecStatus::Running)
    {
        eprintln!(
            "session {id} still has running executions; leaving it running (stop it with `rh stop {id}`)"
        );
    } else {
        endpoint.connect().await?.stop(id).await?;
    }
    Ok(())
}

pub async fn run(
    endpoint: &Endpoint,
    args: Run,
    create: impl FnOnce(SessionOptions) -> Result<CreateParams>,
) -> Result<ExitCode> {
    let prompt = read_text(&args.prompt)?;
    if prompt.trim().is_empty() {
        bail!("the prompt is empty");
    }
    let broker = endpoint.connect().await?;
    let model_update = args.new.model.clone();
    let effort_update = args.new.effort.clone();
    let (id, created) = match args.session {
        Some(session) => (session, false),
        None => (broker.create(create(args.new)?).await?.0, true),
    };
    let mut session = broker.attach(&id).await?;
    if !created && (model_update.is_some() || effort_update.is_some()) {
        let mut patch = serde_json::Map::new();
        if let Some(model) = model_update {
            patch.insert("model".into(), model.into());
        }
        if let Some(effort) = effort_update {
            patch.insert("effort".into(), effort.into());
        }
        session
            .rpc
            .call::<Value>(methods::UPDATE, Value::Object(patch))
            .await?;
    }
    let mut live = Live::subscribe(&session.rpc).await?;
    let mut target_turn = None;

    let cancel_elicitation = async |elicitation: &Elicitation| -> Result<()> {
        if !args.json {
            let what = match elicitation.mode {
                ElicitationMode::Form { .. } => "display the input form",
                ElicitationMode::Url { .. } => "ask to open a web page",
            };
            eprintln!("rh run cannot {what}; cancelling it: {}", elicitation.message);
        }
        let params = ElicitationParams {
            elicitation_id: elicitation.id.clone(),
            action: ElicitationAction::Cancel,
        };
        // Another client may have been faster.
        let _ = session
            .rpc
            .call::<Value>(methods::ELICITATION_RESPOND, params)
            .await;
        Ok(())
    };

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

    let sent = match send(&session, prompt).await {
        Ok(sent) => sent,
        Err(error) => {
            if created {
                let _ = stop_created_session(endpoint, &session, &id).await;
            }
            return Err(error);
        }
    };
    let prompt_id = match sent {
        PromptResult::Command { output, .. } => {
            print(output)?;
            if created {
                stop_created_session(endpoint, &session, &id).await?;
            }
            return exit_code(None);
        }
        PromptResult::Queued { prompt_id } => prompt_id,
    };

    let outcome = loop {
        let notification = session
            .notifications
            .recv()
            .await
            .context("the connection closed")?;
        let event = match Update::read(notification)? {
            Some(Update::Event(event)) => event,
            Some(Update::Lagged) => {
                let old = std::mem::replace(&mut live, Live::subscribe(&session.rpc).await?);
                if let Some(message) = live
                    .0
                    .state
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.prompt_id.as_ref() == Some(&prompt_id))
                {
                    target_turn = message.turn_id.clone();
                }
                if let Some(outcome) = target_turn
                    .as_ref()
                    .and_then(|turn| live.0.state.turn_outcomes.get(turn))
                {
                    break Some(outcome.clone());
                }
                if matches!(live.0.status, SessionStatus::Idle | SessionStatus::Failed) {
                    let waited: WaitResult = session
                        .rpc
                        .call(
                            methods::WAIT,
                            WaitParams {
                                prompt_id: Some(prompt_id.clone()),
                            },
                        )
                        .await?;
                    break waited.outcome;
                }
                for approval in &live.0.state.approvals {
                    if !old.0.state.approvals.contains(approval) {
                        answer(approval).await?;
                    }
                }
                if target_turn.is_some() {
                    for elicitation in &live.0.state.elicitations {
                        cancel_elicitation(elicitation).await?;
                    }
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
            Event::PromptDequeued {
                prompt_id: id,
                turn_id,
            } if id == prompt_id => {
                target_turn = turn_id;
                if target_turn.is_none() {
                    break Some(TurnOutcome::Cancelled);
                }
            }
            Event::ToolStarted { run } if !args.json => eprintln!("[{}] {}", run.name, run.title),
            Event::Notice { notice } if !args.json && notice.level != NoticeLevel::Info => {
                eprintln!("{}: {}", notice.source, notice.text);
            }
            Event::ApprovalRequested { approval } => answer(&approval).await?,
            Event::ElicitationRequested { elicitation } if target_turn.is_some() => {
                cancel_elicitation(&elicitation).await?;
            }
            Event::TurnFinished { turn_id, outcome } if target_turn.as_ref() == Some(&turn_id) => {
                break Some(outcome);
            }
            Event::PersistenceFailed { error } => break Some(TurnOutcome::Failed { error }),
            _ => {}
        }
    };

    let waited: WaitResult = session
        .rpc
        .call(
            methods::WAIT,
            WaitParams {
                prompt_id: Some(prompt_id),
            },
        )
        .await?;
    if !args.json
        && let (Some(TurnOutcome::Completed), Some(text)) = (&waited.outcome, waited.text)
    {
        print_answer(&text)?;
    }
    if created {
        stop_created_session(endpoint, &session, &id).await?;
    }
    exit_code(waited.outcome.or(outcome))
}
