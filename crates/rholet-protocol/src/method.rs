//! Parameter and result shapes of the public API.

use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod session {
    pub const GET: &str = "session.get";
    pub const HISTORY: &str = "session.history";
    pub const EVENTS: &str = "session.events";
    pub const SUMMARY: &str = "session.summary";
    pub const SUBSCRIBE: &str = "session.subscribe";
    pub const UNSUBSCRIBE: &str = "session.unsubscribe";
    pub const PROMPT: &str = "session.prompt";
    pub const CANCEL: &str = "session.cancel";
    pub const UPDATE: &str = "session.update";
    pub const WAIT: &str = "session.wait";
    pub const SHUTDOWN: &str = "session.shutdown";
    pub const APPROVAL_LIST: &str = "approval.list";
    pub const APPROVAL_RESPOND: &str = "approval.respond";
    pub const COMMAND_LIST: &str = "command.list";
    pub const COMMAND_RUN: &str = "command.run";
    pub const TOOL_LIST: &str = "tool.list";
    pub const MODEL_LIST: &str = "model.list";
    pub const PLUGIN_LIST: &str = "plugin.list";
    pub const PLUGIN_ENABLE: &str = "plugin.enable";
    pub const PLUGIN_DISABLE: &str = "plugin.disable";
    pub const PLUGIN_RELOAD: &str = "plugin.reload";
    pub const PLUGIN_CALL: &str = "plugin.call";
    pub const DISCOVER: &str = "rpc.discover";

    pub const ALL: &[&str] = &[
        GET,
        HISTORY,
        EVENTS,
        SUMMARY,
        SUBSCRIBE,
        UNSUBSCRIBE,
        PROMPT,
        CANCEL,
        UPDATE,
        WAIT,
        SHUTDOWN,
        APPROVAL_LIST,
        APPROVAL_RESPOND,
        COMMAND_LIST,
        COMMAND_RUN,
        TOOL_LIST,
        MODEL_LIST,
        PLUGIN_LIST,
        PLUGIN_ENABLE,
        PLUGIN_DISABLE,
        PLUGIN_RELOAD,
        PLUGIN_CALL,
        DISCOVER,
    ];
}

pub mod broker {
    pub const LIST: &str = "sessions.list";
    pub const CREATE: &str = "sessions.create";
    pub const START: &str = "sessions.start";
    pub const STOP: &str = "sessions.stop";
    pub const DELETE: &str = "sessions.delete";
    pub const ATTACH: &str = "sessions.attach";
    pub const DISCOVER: &str = "rpc.discover";

    pub const ALL: &[&str] = &[LIST, CREATE, START, STOP, DELETE, ATTACH, DISCOVER];
}

pub mod notification {
    pub const EVENT: &str = "event";
    /// The connection fell behind and its queued events were dropped. Subscribe again to get a
    /// fresh snapshot.
    pub const LAGGED: &str = "events.lagged";
    /// The session was stopped on purpose. A connection that ends without it means a crash or a
    /// network failure.
    pub const CLOSED: &str = "session.closed";
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptParams {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<ImageInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageInput {
    pub media_type: String,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptResult {
    Queued { prompt_id: PromptId },
    Command { name: String, output: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CancelParams {
    pub clear_queue: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UpdateParams {
    pub title: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaitParams {
    /// Wait for the turn that consumed this prompt, instead of merely waiting for the session to idle.
    #[serde(default)]
    pub prompt_id: Option<PromptId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EventsParams {
    /// Return durable events with a sequence number above this cursor.
    pub after: Option<u64>,
    /// Maximum number of events. The server may return fewer to stay within the wire size limit.
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventsPage {
    /// Durable events in ascending sequence order. Volatile streaming events are not replayable.
    pub events: Vec<crate::EventEnvelope>,
    pub has_more: bool,
    /// Pass this sequence number as `after` to fetch the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaitResult {
    pub outcome: Option<TurnOutcome>,
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HistoryParams {
    /// Return messages older than this message id. Without it, return the newest page.
    pub before: Option<MessageId>,
    /// Maximum number of messages. The server may return fewer to stay within the wire size limit.
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalParams {
    pub approval_id: ApprovalId,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandParams {
    pub name: String,
    #[serde(default)]
    pub args: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    pub plugin: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub plugin: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginParams {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCallParams {
    pub plugin: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoverResult {
    pub version: String,
    pub protocol: u32,
    pub methods: Vec<String>,
}

impl DiscoverResult {
    pub fn new(methods: &[&str]) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: PROTOCOL_VERSION,
            methods: methods.iter().map(|m| m.to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CreateParams {
    /// Defaults to the working directory of the process serving the request.
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub title: Option<String>,
    pub parent: Option<SessionId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionParams {
    /// A full id or an unambiguous prefix.
    pub session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRef {
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(flatten)]
    pub meta: SessionMeta,
    pub status: SessionStatus,
    pub updated_at: u64,
    pub message_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_error: Option<String>,
}
