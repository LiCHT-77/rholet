use crate::args;
use crate::sessions;
use crate::stdio;
use anyhow::{Context, Result, bail};
use rholet_client::{Endpoint, Live, SessionConnection, Update};
use rholet_protocol::{
    Approval, Decision, Elicitation, ElicitationAction, ElicitationMode, Event, EventEnvelope, ExecStatus,
    NoticeLevel, PromptId, SessionStatus, Snapshot, TurnId, TurnOutcome,
    method::{ApprovalParams, ElicitationParams, PromptResult, WaitParams, WaitResult, session as methods},
};
use serde_json::{Map, Value, json};
use std::{mem, ops::ControlFlow, process::ExitCode};

async fn stop_created_session(endpoint: &Endpoint, session: &SessionConnection, id: &str) -> Result<()> {
    let snapshot: Snapshot = session.rpc.call(methods::GET, json!({})).await?;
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

fn settings_patch(options: &args::SessionOptions) -> Map<String, Value> {
    let mut patch = Map::new();
    if let Some(model) = &options.model {
        patch.insert("model".into(), model.clone().into());
    }
    if let Some(effort) = &options.effort {
        patch.insert("effort".into(), effort.clone().into());
    }
    patch
}

pub async fn run(endpoint: &Endpoint, args: args::Run, remote: bool) -> Result<ExitCode> {
    let prompt = stdio::read_prompt(&args.prompt)?;
    let broker = endpoint.connect().await?;
    let patch = settings_patch(&args.new);
    let (id, created) = match args.session {
        Some(session) => (session, false),
        None => (
            broker.create(sessions::create_params(args.new, remote)?).await?.0,
            true,
        ),
    };
    let session = broker.attach(&id).await?;
    if !created && !patch.is_empty() {
        session
            .rpc
            .call::<Value>(methods::UPDATE, Value::Object(patch))
            .await?;
    }
    let live = Live::subscribe(&session.rpc).await?;

    let sent = match sessions::send(&session, prompt).await {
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
            stdio::print(output)?;
            if created {
                stop_created_session(endpoint, &session, &id).await?;
            }
            return sessions::exit_code(None);
        }
        PromptResult::Queued { prompt_id } => prompt_id,
    };

    let mut prompt = QueuedPrompt {
        session,
        session_id: id,
        live,
        id: prompt_id,
        turn: None,
        json: args.json,
        on_approval: args.on_approval,
    };
    let outcome = prompt.follow().await?;
    let waited = prompt.wait().await?;
    if !args.json
        && let (Some(TurnOutcome::Completed), Some(text)) = (&waited.outcome, waited.text)
    {
        stdio::print_answer(&text)?;
    }
    if created {
        stop_created_session(endpoint, &prompt.session, &prompt.session_id).await?;
    }
    sessions::exit_code(waited.outcome.or(outcome))
}

/// The prompt of this run, followed from the queue to the end of its turn.
struct QueuedPrompt {
    session: SessionConnection,
    session_id: String,
    live: Live,
    id: PromptId,
    /// Unknown until the prompt leaves the queue.
    turn: Option<TurnId>,
    json: bool,
    on_approval: args::OnApproval,
}

impl QueuedPrompt {
    async fn follow(&mut self) -> Result<Option<TurnOutcome>> {
        loop {
            let notification = self
                .session
                .notifications
                .recv()
                .await
                .context("the connection closed")?;
            let step = match Update::read(notification)? {
                Some(Update::Event(event)) => self.on_event(*event).await?,
                Some(Update::Lagged) => self.catch_up().await?,
                Some(Update::Closed) => bail!("the session was stopped"),
                None => continue,
            };
            if let ControlFlow::Break(outcome) = step {
                return Ok(outcome);
            }
        }
    }

    async fn on_event(&mut self, event: EventEnvelope) -> Result<ControlFlow<Option<TurnOutcome>>> {
        self.live.apply(&event);
        if self.json {
            stdio::print(json!(event))?;
        } else {
            report_progress(&event.event);
        }
        match event.event {
            Event::PromptDequeued { prompt_id, turn_id } if prompt_id == self.id => {
                self.turn = turn_id;
                if self.turn.is_none() {
                    return Ok(ControlFlow::Break(Some(TurnOutcome::Cancelled)));
                }
            }
            Event::ApprovalRequested { approval } => self.answer(&approval).await,
            Event::ElicitationRequested { elicitation } if self.turn.is_some() => {
                self.cancel_elicitation(&elicitation).await;
            }
            Event::TurnFinished { turn_id, outcome } if self.turn.as_ref() == Some(&turn_id) => {
                return Ok(ControlFlow::Break(Some(outcome)));
            }
            Event::PersistenceFailed { error } => {
                return Ok(ControlFlow::Break(Some(TurnOutcome::Failed { error })));
            }
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Takes a fresh snapshot after events were dropped and acts on what they would have told.
    async fn catch_up(&mut self) -> Result<ControlFlow<Option<TurnOutcome>>> {
        let fresh = Live::subscribe(&self.session.rpc).await?;
        let old = mem::replace(&mut self.live, fresh);
        let state = &self.live.0.state;
        if let Some(message) = state
            .messages
            .iter()
            .rev()
            .find(|m| m.prompt_id.as_ref() == Some(&self.id))
        {
            self.turn = message.turn_id.clone();
        }
        if let Some(outcome) = self.turn.as_ref().and_then(|turn| state.turn_outcomes.get(turn)) {
            return Ok(ControlFlow::Break(Some(outcome.clone())));
        }
        if matches!(self.live.0.status, SessionStatus::Idle | SessionStatus::Failed) {
            return Ok(ControlFlow::Break(self.wait().await?.outcome));
        }
        for approval in &state.approvals {
            if !old.0.state.approvals.contains(approval) {
                self.answer(approval).await;
            }
        }
        if self.turn.is_some() {
            for elicitation in &state.elicitations {
                self.cancel_elicitation(elicitation).await;
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    async fn wait(&self) -> Result<WaitResult> {
        let params = WaitParams {
            prompt_id: Some(self.id.clone()),
        };
        Ok(self.session.rpc.call(methods::WAIT, params).await?)
    }

    async fn answer(&self, approval: &Approval) {
        let decision = match self.on_approval {
            args::OnApproval::Wait => {
                eprintln!(
                    "waiting for approval: {}\n  rh approve {} {}",
                    approval.title, self.session_id, approval.id
                );
                return;
            }
            args::OnApproval::Allow => Decision::Allow,
            args::OnApproval::Deny => Decision::Deny,
        };
        let params = ApprovalParams {
            approval_id: approval.id.clone(),
            decision,
            reason: None,
        };
        // Another client may have been faster.
        let _ = self
            .session
            .rpc
            .call::<Value>(methods::APPROVAL_RESPOND, params)
            .await;
    }

    async fn cancel_elicitation(&self, elicitation: &Elicitation) {
        if !self.json {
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
        let _ = self
            .session
            .rpc
            .call::<Value>(methods::ELICITATION_RESPOND, params)
            .await;
    }
}

fn report_progress(event: &Event) {
    match event {
        Event::ToolStarted { run } => eprintln!("[{}] {}", run.name, run.title),
        Event::Notice { notice } if notice.level != NoticeLevel::Info => {
            eprintln!("{}: {}", notice.source, notice.text);
        }
        _ => {}
    }
}
