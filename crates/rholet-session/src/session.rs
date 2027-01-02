use crate::{exec::process::ExecProcess, hub::Hub, mcp::handle::McpHandle, telemetry::Span};
use anyhow::Result;
use rholet_client::{LocalBroker, Notification, RpcClient};
use rholet_plugin::registry::Registry;
use rholet_plugin::{PluginHost, PluginSpec};
use rholet_protocol::{
    Approval, ApprovalId, CallId, ChatMessage, Decision, Elicitation, ElicitationAction, ElicitationId,
    ElicitationMode, ErrorObject, Event, EventEnvelope, MessageId, Notice, NoticeId, NoticeLevel, PromptId,
    QueuedPrompt, RpcResult, TurnId,
    method::{ApprovalParams, CommandInfo, ElicitationParams, PromptParams, PromptResult, UpdateParams},
    now_ms,
    state::Block,
    validate_content,
};
use rholet_store::{Config, Paths};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub struct Session {
    pub hub: Hub,
    pub paths: Paths,
    pub broker: LocalBroker,
    pub config: Mutex<Arc<Config>>,
    pub specs: Mutex<BTreeMap<String, PluginSpec>>,
    pub registry: Mutex<Registry>,
    pub host: Mutex<Option<PluginHost>>,
    pub loading: tokio::sync::Mutex<()>,
    pub reload_lock: tokio::sync::RwLock<()>,
    pub turn: Mutex<Option<ActiveTurn>>,
    pub submissions: Mutex<(usize, usize, CancellationToken)>,
    pub work: Notify,
    pub approvals: Mutex<HashMap<ApprovalId, ApprovalSlot>>,
    pub elicitations: Mutex<HashMap<ElicitationId, ElicitationSlot>>,
    pub streams: Mutex<HashMap<u32, Stream>>,
    pub outputs: Mutex<HashMap<CallId, String>>,
    pub flushes: mpsc::UnboundedSender<CallId>,
    pub connections: Mutex<HashMap<u32, Connection>>,
    pub mcp: Mutex<HashMap<u32, McpHandle>>,
    pub execs: Mutex<HashMap<rholet_protocol::ExecId, Arc<ExecProcess>>>,
    pub event_lanes: Mutex<HashMap<String, Arc<EventLane>>>,
    pub context_cover: Mutex<Option<(u32, MessageId)>>,
    pub listening: Notify,
    pub shutdown: CancellationToken,
    pub telemetry: crate::telemetry::Telemetry,
}

#[derive(Clone)]
pub struct ActiveTurn {
    pub id: TurnId,
    pub cancel: CancellationToken,
}

pub enum ApprovalSlot {
    Waiting(oneshot::Sender<ApprovalParams>),
    Answered(ApprovalParams),
}

pub enum ElicitationSlot {
    Waiting(oneshot::Sender<ElicitationAction>),
    Answered(ElicitationAction),
}

pub enum CommandResult {
    Output(String),
    Prompt(String),
}

pub struct Stream {
    pub message: ChatMessage,
    pub live: bool,
    pub telemetry: ModelTelemetry,
}

pub struct ModelTelemetry {
    pub span: Span,
    pub first_chunk_ms: Option<f64>,
    pub response_id: Option<String>,
    pub metrics: crate::telemetry::Attributes,
}

pub struct Connection {
    pub plugin: String,
    pub rpc: RpcClient,
    pub notifications: Arc<tokio::sync::Mutex<mpsc::Receiver<Notification>>>,
}

pub struct EventLane {
    events: Mutex<VecDeque<EventEnvelope>>,
    wake: Notify,
    capacity: usize,
    closed: AtomicBool,
    /// Set after the first durable event overflow reported to the user, reset when the lane catches up.
    pub overflow_notified: AtomicBool,
}

pub enum EventLanePush {
    Queued,
    VolatileDropped,
    DurableOverflow(Box<EventEnvelope>),
    Closed,
}

impl EventLane {
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
            capacity,
            closed: AtomicBool::new(false),
            overflow_notified: AtomicBool::new(false),
        }
    }

    /// Queues an event within the lane's memory bound. Volatile streaming events may be dropped or
    /// evicted, but a durable state transition displaces them so completion and approval events are
    /// not starved by streaming text.
    pub fn push(&self, event: EventEnvelope) -> EventLanePush {
        if self.closed.load(Ordering::Relaxed) {
            return EventLanePush::Closed;
        }
        let durable = event.event.is_durable();
        let mut events = self.events.lock().unwrap();
        if events.len() >= self.capacity {
            if !durable {
                return EventLanePush::VolatileDropped;
            }
            let Some(volatile) = events.iter().position(|queued| !queued.event.is_durable()) else {
                return EventLanePush::DurableOverflow(Box::new(event));
            };
            events.remove(volatile);
        }
        events.push_back(event);
        drop(events);
        self.wake.notify_one();
        EventLanePush::Queued
    }

    pub async fn next(&self) -> Option<EventEnvelope> {
        loop {
            if let Some(event) = self.events.lock().unwrap().pop_front() {
                return Some(event);
            }
            if self.closed.load(Ordering::Relaxed) {
                return None;
            }
            self.wake.notified().await;
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }
}

struct SubmissionGuard {
    session: Arc<Session>,
    active: bool,
}

impl SubmissionGuard {
    fn activate(&mut self) {
        if self.active {
            return;
        }
        self.session.submissions.lock().unwrap().1 += 1;
        self.active = true;
    }
}

impl Drop for SubmissionGuard {
    fn drop(&mut self) {
        let mut submissions = self.session.submissions.lock().unwrap();
        submissions.0 = submissions.0.saturating_sub(1);
        if self.active {
            submissions.1 = submissions.1.saturating_sub(1);
        }
    }
}

impl Session {
    pub fn config(&self) -> Arc<Config> {
        self.config.lock().unwrap().clone()
    }

    pub fn notify(&self, source: &str, level: NoticeLevel, text: impl Into<String>) {
        let notice = Notice {
            id: NoticeId::generate(),
            level,
            source: source.into(),
            text: text.into(),
            created_at: now_ms(),
        };
        if let Err(error) = self.hub.commit(Event::Notice { notice }) {
            tracing::debug!("cannot record a notice: {error}");
        }
    }

    fn begin_submission(self: &Arc<Self>) -> (CancellationToken, SubmissionGuard) {
        let mut submissions = self.submissions.lock().unwrap();
        if submissions.0 == 0 || submissions.2.is_cancelled() {
            submissions.2 = self.shutdown.child_token();
        }
        submissions.0 += 1;
        (
            submissions.2.clone(),
            SubmissionGuard {
                session: self.clone(),
                active: false,
            },
        )
    }

    pub async fn prompt(self: &Arc<Self>, params: PromptParams) -> RpcResult<PromptResult> {
        let (submit, mut submission) = self.begin_submission();
        let cancelled = || ErrorObject::new(ErrorObject::CONFLICT, "the prompt was cancelled");
        let reload = tokio::select! {
            () = submit.cancelled() => return Err(cancelled()),
            reload = self.reload_lock.read() => reload,
        };
        submission.activate();
        drop(reload);
        let mut text = params.text;
        if text.starts_with('/') {
            self.activate_startup().await;
        }
        if let Some(line) = text.strip_prefix('/') {
            let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let _ = self
                .run_hooks("command.before", json!({"name": name, "args": args}), &submit)
                .await;
            if submit.is_cancelled() {
                return Err(cancelled());
            }
            if self.commands().iter().any(|c| c.name == name) {
                let result = self.run_command(name, args, &submit).await;
                if submit.is_cancelled() {
                    return Err(cancelled());
                }
                match result? {
                    CommandResult::Output(output) => {
                        return Ok(PromptResult::Command {
                            name: name.into(),
                            output,
                        });
                    }
                    CommandResult::Prompt(expanded) => text = expanded,
                }
            }
        }
        if text.trim().is_empty() && params.images.is_empty() {
            return Err(ErrorObject::invalid_params("the prompt is empty"));
        }
        self.activate_startup().await;
        if submit.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "the prompt was cancelled",
            ));
        }
        let payload = json!({"text": text});
        let submitted = self.run_hooks("prompt.submit", payload, &submit).await;
        if submit.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "the prompt was cancelled",
            ));
        }
        let text = submitted.map_err(|reason| ErrorObject::new(ErrorObject::CONFLICT, reason))?["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut blocks: Vec<_> = params
            .images
            .into_iter()
            .map(|image| Block::Image {
                media_type: image.media_type,
                data: image.data,
            })
            .collect();
        if !text.is_empty() {
            blocks.push(Block::Text { text });
        }
        let prompt = QueuedPrompt {
            id: PromptId::generate(),
            blocks,
        };
        let prompt_id = prompt.id.clone();
        self.hub
            .commit(Event::PromptQueued { prompt })
            .map_err(ErrorObject::internal)?;
        self.work.notify_one();
        Ok(PromptResult::Queued { prompt_id })
    }

    pub async fn stop_children(&self) {
        let id = self.hub.read(|s| s.meta.id.clone());
        if let Err(e) = self.broker.stop_children(&id).await {
            tracing::error!("cannot stop the sessions started by this one: {e:#}");
        }
    }

    pub fn cancel(&self, clear_queue: bool) -> Result<bool, String> {
        let mut queue_error = None;
        if clear_queue {
            for prompt in self.hub.read(|s| s.queue.clone()) {
                if let Err(error) = self.hub.commit(Event::PromptDequeued {
                    prompt_id: prompt.id,
                    turn_id: None,
                }) {
                    queue_error.get_or_insert(error);
                }
            }
        }
        let submitting = {
            let submissions = self.submissions.lock().unwrap();
            submissions.2.cancel();
            submissions.0 > 0
        };
        let turn = self.turn.lock().unwrap().clone();
        if let Some(turn) = &turn {
            turn.cancel.cancel();
        }
        if let Some(error) = queue_error {
            return Err(error);
        }
        Ok(turn.is_some() || submitting)
    }

    pub fn update(&self, UpdateParams { title, model, effort }: UpdateParams) -> RpcResult<()> {
        if model.as_deref().is_some_and(|m| {
            !m.split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        }) {
            return Err(ErrorObject::invalid_params(
                "a model is written as provider/model",
            ));
        }
        if effort
            .as_deref()
            .is_some_and(|e| e.is_empty() || e.chars().any(char::is_whitespace))
        {
            return Err(ErrorObject::invalid_params("an effort is one word"));
        }
        self.hub
            .commit_if(|state| {
                let title = title.filter(|t| state.meta.title.as_ref() != Some(t));
                let model = model.filter(|m| {
                    state.meta.model.as_ref() != Some(m) || state.meta.model_from_config != Some(false)
                });
                let effort = effort.filter(|e| {
                    state.meta.effort.as_ref() != Some(e) || state.meta.effort_from_config != Some(false)
                });
                (title.is_some() || model.is_some() || effort.is_some()).then_some(Event::SessionUpdated {
                    model_from_config: model.as_ref().map(|_| false),
                    effort_from_config: effort.as_ref().map(|_| false),
                    clear_model: false,
                    clear_effort: false,
                    title,
                    model,
                    effort,
                })
            })
            .map_err(ErrorObject::internal)?;
        Ok(())
    }

    pub fn commands(&self) -> Vec<CommandInfo> {
        let mut commands = BTreeMap::new();
        for spec in self.available() {
            for (name, description) in &spec.manifest.commands {
                let info = CommandInfo {
                    name: name.clone(),
                    description: description.clone(),
                    plugin: spec.manifest.name.clone(),
                };
                commands.insert(name.clone(), info);
            }
        }
        for entry in self
            .registry
            .lock()
            .unwrap()
            .unique(rholet_plugin::registry::Kind::Command)
        {
            let info = CommandInfo {
                name: entry.offer.name.clone(),
                description: entry.offer.spec["description"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                plugin: entry.plugin,
            };
            commands.insert(entry.offer.name, info);
        }
        commands.into_values().collect()
    }

    pub async fn request_approval(
        &self,
        approval: Approval,
        cancel: &CancellationToken,
    ) -> Result<Option<ApprovalParams>, String> {
        let id = approval.id.clone();
        let answer = {
            let mut slots = self.approvals.lock().unwrap();
            match slots.remove(&id) {
                Some(ApprovalSlot::Answered(answer)) => Err(answer),
                _ => {
                    let (reply, answer) = oneshot::channel();
                    slots.insert(id.clone(), ApprovalSlot::Waiting(reply));
                    Ok(answer)
                }
            }
        };
        let waiting = match answer {
            Err(answer) => return Ok(Some(answer)),
            Ok(waiting) => waiting,
        };
        if let Err(error) = self.hub.commit_if(|state| {
            (!state.approvals.contains(&approval)).then_some(Event::ApprovalRequested { approval })
        }) {
            self.approvals.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = Withdraw {
            session: self,
            id: &id,
        };
        let answer = tokio::select! {
            answer = waiting => answer.ok(),
            () = cancel.cancelled() => None,
        };
        drop(guard);
        Ok(answer)
    }

    pub async fn request_elicitation(
        &self,
        elicitation: Elicitation,
        cancel: &CancellationToken,
    ) -> Result<Option<ElicitationAction>, String> {
        let id = elicitation.id.clone();
        let answer = {
            let mut slots = self.elicitations.lock().unwrap();
            match slots.remove(&id) {
                Some(ElicitationSlot::Answered(answer)) => Err(answer),
                _ => {
                    let (reply, answer) = oneshot::channel();
                    slots.insert(id.clone(), ElicitationSlot::Waiting(reply));
                    Ok(answer)
                }
            }
        };
        let waiting = match answer {
            Err(answer) => return Ok(Some(answer)),
            Ok(waiting) => waiting,
        };
        if let Err(error) = self.hub.commit_if(|state| {
            (!state.elicitations.contains(&elicitation))
                .then_some(Event::ElicitationRequested { elicitation })
        }) {
            self.elicitations.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = WithdrawElicitation {
            session: self,
            id: &id,
        };
        let answer = tokio::select! {
            answer = waiting => answer.ok(),
            () = cancel.cancelled() => None,
        };
        drop(guard);
        Ok(answer)
    }

    pub fn respond_elicitation(&self, params: ElicitationParams) -> RpcResult<()> {
        let Some(pending) = self.hub.read(|state| {
            state
                .elicitations
                .iter()
                .find(|elicitation| elicitation.id == params.elicitation_id)
                .cloned()
        }) else {
            return Err(ErrorObject::not_found(
                "the elicitation does not exist or was already answered",
            ));
        };
        if let ElicitationAction::Accept { content } = &params.action {
            let content =
                serde_json::to_value(content.clone().unwrap_or_default()).map_err(ErrorObject::internal)?;
            match &pending.mode {
                ElicitationMode::Form { requested_schema } => {
                    validate_content(requested_schema, &content).map_err(ErrorObject::invalid_params)?
                }
                ElicitationMode::Url { .. } if content != json!({}) => {
                    return Err(ErrorObject::invalid_params(
                        "content: a page opened in the browser has no form content",
                    ));
                }
                ElicitationMode::Url { .. } => {}
            }
        }
        let resolved = Event::ElicitationResolved {
            elicitation_id: params.elicitation_id.clone(),
            action: params.action.clone(),
        };
        let mut slots = self.elicitations.lock().unwrap();
        let committed = self
            .hub
            .commit_if(|state| {
                state
                    .elicitations
                    .iter()
                    .any(|elicitation| elicitation.id == params.elicitation_id)
                    .then_some(resolved)
            })
            .map_err(ErrorObject::internal)?;
        if !committed {
            return Err(ErrorObject::not_found(
                "the elicitation does not exist or was already answered",
            ));
        }
        match slots.remove(&params.elicitation_id) {
            Some(ElicitationSlot::Waiting(reply)) => {
                let _ = reply.send(params.action);
            }
            _ => {
                slots.insert(
                    params.elicitation_id.clone(),
                    ElicitationSlot::Answered(params.action),
                );
            }
        }
        Ok(())
    }

    pub fn respond(&self, params: ApprovalParams) -> RpcResult<()> {
        let resolved = Event::ApprovalResolved {
            approval_id: params.approval_id.clone(),
            decision: params.decision,
        };
        let mut slots = self.approvals.lock().unwrap();
        let pending = |id: &ApprovalId| self.hub.read(|s| s.approvals.iter().any(|a| &a.id == id));
        if !pending(&params.approval_id) {
            return Err(ErrorObject::not_found(
                "the approval does not exist or was already answered",
            ));
        }
        self.hub.commit(resolved).map_err(ErrorObject::internal)?;
        match slots.remove(&params.approval_id) {
            Some(ApprovalSlot::Waiting(reply)) => {
                let _ = reply.send(params);
            }
            _ => {
                slots.insert(params.approval_id.clone(), ApprovalSlot::Answered(params));
            }
        }
        Ok(())
    }
}

struct WithdrawElicitation<'a> {
    session: &'a Session,
    id: &'a ElicitationId,
}

impl Drop for WithdrawElicitation<'_> {
    fn drop(&mut self) {
        self.session.elicitations.lock().unwrap().remove(self.id);
        let _ = self.session.hub.commit_if(|state| {
            state
                .elicitations
                .iter()
                .any(|elicitation| &elicitation.id == self.id)
                .then(|| Event::ElicitationResolved {
                    elicitation_id: self.id.clone(),
                    action: ElicitationAction::Cancel,
                })
        });
    }
}

struct Withdraw<'a> {
    session: &'a Session,
    id: &'a ApprovalId,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.session.approvals.lock().unwrap().remove(self.id);
        let _ = self.session.hub.commit_if(|state| {
            state
                .approvals
                .iter()
                .any(|a| &a.id == self.id)
                .then(|| Event::ApprovalResolved {
                    approval_id: self.id.clone(),
                    decision: Decision::Deny,
                })
        });
    }
}

pub async fn write_index(session: Arc<Session>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        rholet_store::Index::open(&session.paths)?.upsert(&session.hub.summary())
    })
    .await?
}
