use crate::{
    exec::process::ExecProcess,
    hub::Hub,
    lane::EventLane,
    mcp::handle::McpHandle,
    telemetry::{Attributes, Span, Telemetry},
};
use anyhow::Result;
use rholet_client::{LocalBroker, Notification, RpcClient};
use rholet_plugin::{PluginHost, PluginSpec, registry::Registry};
use rholet_protocol::{
    ApprovalId, CallId, ChatMessage, ElicitationAction, ElicitationId, ExecId, MessageId, TurnId,
    method::ApprovalParams,
};
use rholet_store::{Config, Index, Paths};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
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
    pub execs: Mutex<HashMap<ExecId, Arc<ExecProcess>>>,
    pub event_lanes: Mutex<HashMap<String, Arc<EventLane>>>,
    pub context_cover: Mutex<Option<(u32, MessageId)>>,
    pub listening: Notify,
    pub shutdown: CancellationToken,
    pub telemetry: Telemetry,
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
    pub metrics: Attributes,
}

pub struct Connection {
    pub plugin: String,
    pub rpc: RpcClient,
    pub notifications: Arc<tokio::sync::Mutex<mpsc::Receiver<Notification>>>,
}

impl Session {
    pub fn config(&self) -> Arc<Config> {
        self.config.lock().unwrap().clone()
    }

    pub async fn stop_children(&self) {
        let id = self.hub.read(|s| s.meta.id.clone());
        if let Err(e) = self.broker.stop_children(&id).await {
            tracing::error!("cannot stop the sessions started by this one: {e:#}");
        }
    }
}

pub async fn write_index(session: Arc<Session>) -> Result<()> {
    tokio::task::spawn_blocking(move || Index::open(&session.paths)?.upsert(&session.hub.summary())).await?
}
