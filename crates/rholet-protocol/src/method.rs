//! Parameter and result shapes of the public API.

pub mod broker;
pub mod notification;
pub mod session;

use crate::events;
use crate::ids;
use crate::records;
use serde::{Deserialize, Serialize, de};
use serde_json::Value;
use std::{fmt, str::FromStr};

pub const PROTOCOL_VERSION: u32 = 6;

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
    Queued { prompt_id: ids::PromptId },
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaitParams {
    /// Wait for the turn that consumed this prompt, instead of merely waiting for the session to idle.
    #[serde(default)]
    pub prompt_id: Option<ids::PromptId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventCursor {
    pub generation: u64,
    pub sequence: u64,
}

impl EventCursor {
    pub fn new(generation: u64, sequence: u64) -> Self {
        Self { generation, sequence }
    }
}

impl fmt::Display for EventCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.generation, self.sequence)
    }
}

impl FromStr for EventCursor {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (generation, sequence) = text
            .split_once(':')
            .ok_or_else(|| "an event cursor is written as generation:sequence".to_owned())?;
        Ok(Self {
            generation: generation
                .parse()
                .map_err(|_| "an event cursor has an invalid generation".to_owned())?,
            sequence: sequence
                .parse()
                .map_err(|_| "an event cursor has an invalid sequence".to_owned())?,
        })
    }
}

impl Serialize for EventCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for EventCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EventsParams {
    /// Return durable events after this opaque cursor. Omit it to replay the current journal generation.
    pub after: Option<EventCursor>,
    /// Maximum number of events. The server may return fewer to stay within the wire size limit.
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventsPage {
    /// Durable events in ascending sequence order. Volatile streaming events are not replayable.
    pub events: Vec<events::EventEnvelope>,
    pub has_more: bool,
    /// Pass this opaque cursor as `after` to fetch the next page.
    pub next_after: EventCursor,
    /// True when `after` belonged to a journal generation replaced by compaction. In that case this
    /// page restarts at the beginning of the current generation instead of silently skipping or
    /// replaying events under a stale sequence number.
    pub cursor_reset: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecParams {
    pub exec_id: ids::ExecId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecWaitParams {
    pub exec_id: ids::ExecId,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// First unread output byte. Output arriving after it wakes the wait.
    #[serde(default)]
    pub offset: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecReadParams {
    pub exec_id: ids::ExecId,
    /// First output byte to read. Omit it for a bounded head+tail snapshot of the whole log.
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub max_output: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecWaitReason {
    Output,
    Exited,
    Stopped,
    Interrupted,
    Timeout,
    /// A user prompt arrived while waiting. The execution itself was not stopped.
    Prompt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecWaitResult {
    pub exec: records::Exec,
    pub reason: ExecWaitReason,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecOutput {
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    pub total_bytes: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaitResult {
    pub outcome: Option<records::TurnOutcome>,
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<ids::TurnId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HistoryParams {
    /// Return messages older than this message id. Without it, return the newest page.
    pub before: Option<ids::MessageId>,
    /// Maximum number of messages. The server may return fewer to stay within the wire size limit.
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalParams {
    pub approval_id: ids::ApprovalId,
    pub decision: records::Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ElicitationParams {
    pub elicitation_id: ids::ElicitationId,
    #[serde(flatten)]
    pub action: records::ElicitationAction,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Override whether the initial values came from configuration. Used when one session
    /// inherits another session's effective values; omitted values are session-specific.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_from_config: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_from_config: Option<bool>,
    pub title: Option<String>,
    pub parent: Option<ids::SessionId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionParams {
    /// A full id or an unambiguous prefix.
    pub session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRef {
    pub session_id: ids::SessionId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(flatten)]
    pub meta: records::SessionMeta,
    pub status: records::SessionStatus,
    pub updated_at: u64,
    pub message_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{CreateParams, ElicitationParams, UpdateParams};
    use crate::records;

    #[test]
    fn unset_effort_is_not_sent_to_older_peers() {
        for params in [
            serde_json::to_value(CreateParams::default()).unwrap(),
            serde_json::to_value(UpdateParams::default()).unwrap(),
        ] {
            assert!(!params.as_object().unwrap().contains_key("effort"));
        }
    }

    #[test]
    fn elicitation_params_flatten_the_action() {
        let params: ElicitationParams = serde_json::from_value(serde_json::json!({
            "elicitation_id": "e",
            "action": "accept",
            "content": {"choice": "a"}
        }))
        .unwrap();
        assert!(matches!(params.action, records::ElicitationAction::Accept { .. }));
        let serialized = serde_json::to_value(&params).unwrap();
        assert_eq!(serialized["action"], "accept");
        assert_eq!(serialized["content"]["choice"], "a");
    }
}
