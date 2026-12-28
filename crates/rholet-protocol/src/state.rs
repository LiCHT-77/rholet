use crate::{ApprovalId, CallId, ElicitationId, ExecId, MessageId, NoticeId, PromptId, SessionId, TurnId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    pub cwd: String,
    pub created_at: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Whether `model` came from configuration rather than a session-specific choice.
    /// Absent in journals written before the distinction was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_from_config: Option<bool>,
    /// Whether `effort` came from configuration rather than a session-specific choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_from_config: Option<bool>,
    #[serde(default)]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub depth: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    WaitingApproval,
    WaitingInput,
    /// The in-memory session can no longer be trusted because its journal rejected a write.
    /// Restarting the session process restores the last persisted state.
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    Image {
        media_type: String,
        data: String,
    },
    ToolCall {
        id: CallId,
        name: String,
        input: Value,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: MessageId,
    pub role: Role,
    pub blocks: Vec<Block>,
    pub created_at: u64,
    /// The queued prompt this user message was made from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<PromptId>,
    /// The turn in which this message was consumed or generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl ChatMessage {
    pub fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    AwaitingApproval,
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
    Interrupted,
}

impl ToolStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Pending | Self::AwaitingApproval | Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRun {
    pub call_id: CallId,
    pub name: String,
    pub input: Value,
    pub title: String,
    pub status: ToolStatus,
    /// Live output while the tool runs. Cleared once `content` holds the final result.
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub content: Vec<Block>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    Running,
    Exited,
    Stopped,
    /// The session process lost the execution before it could observe its end, usually because
    /// the session itself stopped unexpectedly. The log up to that point remains on disk.
    Interrupted,
}

impl ExecStatus {
    pub fn is_finished(self) -> bool {
        self != Self::Running
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Exec {
    pub id: ExecId,
    pub pid: u32,
    /// The command or shell script shown to users. Environment variables are deliberately not
    /// recorded because they commonly contain secrets.
    pub command: String,
    pub cwd: String,
    pub log_path: String,
    pub status: ExecStatus,
    /// First output persistence failure, when one happened. Output after it is not in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_signal: Option<i32>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: ApprovalId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<CallId>,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub reason: String,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    AllowAlways,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Elicitation {
    pub id: ElicitationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<CallId>,
    pub message: String,
    #[serde(flatten)]
    pub mode: ElicitationMode,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ElicitationMode {
    Form {
        /// ACP-compatible restricted JSON Schema. The object is kept as JSON so the same value can
        /// be forwarded to an ACP client without a lossy intermediate model.
        requested_schema: Value,
    },
    /// A page the user opens in a browser. What happens there never passes through rholet.
    Url { url: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationAction {
    Accept {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<BTreeMap<String, Value>>,
    },
    Decline,
    Cancel,
}

impl ElicitationAction {
    pub fn accept(content: BTreeMap<String, Value>) -> Self {
        Self::Accept {
            content: Some(content),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    pub id: PromptId,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Interrupted,
    /// The loop stopped before the request was fully processed, for example at a step or
    /// output-token limit. `reason` is stable machine-readable text such as `max_steps`.
    Incomplete {
        reason: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSource {
    Builtin,
    Installed,
    Path,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PluginState {
    Inactive,
    Active,
    Disabled,
    Failed { error: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub source: PluginSource,
    #[serde(flatten)]
    pub state: PluginState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub id: NoticeId,
    pub level: NoticeLevel,
    pub source: String,
    pub text: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(flatten)]
    pub meta: SessionMeta,
    pub turn: Option<TurnId>,
    #[serde(default)]
    pub last_turn: Option<TurnId>,
    pub last_outcome: Option<TurnOutcome>,
    /// Outcomes by turn, so a client can correlate a prompt with its own turn even when a
    /// later turn has already finished.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub turn_outcomes: BTreeMap<TurnId, TurnOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_error: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolRun>,
    #[serde(default)]
    pub execs: Vec<Exec>,
    pub approvals: Vec<Approval>,
    #[serde(default)]
    pub elicitations: Vec<Elicitation>,
    pub queue: Vec<QueuedPrompt>,
    pub notices: Vec<Notice>,
    pub plugins: Vec<PluginInfo>,
    pub plugin_state: BTreeMap<String, BTreeMap<String, Value>>,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Sequence number of the last event folded into `state`.
    pub seq: u64,
    pub status: SessionStatus,
    pub state: SessionState,
    /// Whether older messages were omitted to keep this snapshot within the wire size limit.
    #[serde(default)]
    pub has_history: bool,
    /// Pass this message id as `before` to `session.history` for the omitted older messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_before: Option<MessageId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    /// Messages in ascending order, ending immediately before the requested cursor.
    pub messages: Vec<ChatMessage>,
    /// Tool runs referenced by the returned messages.
    pub tools: Vec<ToolRun>,
    pub has_more: bool,
    /// Pass this message id as `before` to fetch the next older page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<MessageId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ModelMessage {
    User { id: MessageId, blocks: Vec<Block> },
    Assistant { id: MessageId, blocks: Vec<Block> },
    Tool { results: Vec<ToolResult> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: CallId,
    pub name: String,
    pub content: Vec<Block>,
    pub is_error: bool,
}
