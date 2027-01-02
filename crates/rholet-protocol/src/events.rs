use crate::{
    Approval, ApprovalId, Block, CallId, ChatMessage, Decision, DeltaKind, Elicitation, ElicitationAction,
    ElicitationId, Exec, ExecId, ExecStatus, MessageId, Notice, PluginInfo, PromptId, QueuedPrompt,
    SessionMeta, ToolRun, ToolStatus, TurnId, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, strum::IntoStaticStr)]
#[cfg_attr(test, derive(strum::VariantNames))]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "session.created")]
    #[strum(serialize = "session.created")]
    SessionCreated { meta: SessionMeta },
    #[serde(rename = "session.updated")]
    #[strum(serialize = "session.updated")]
    SessionUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_from_config: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort_from_config: Option<bool>,
        #[serde(default, skip_serializing_if = "is_false")]
        clear_model: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        clear_effort: bool,
    },
    #[serde(rename = "turn.started")]
    #[strum(serialize = "turn.started")]
    TurnStarted { turn_id: TurnId },
    #[serde(rename = "turn.finished")]
    #[strum(serialize = "turn.finished")]
    TurnFinished { turn_id: TurnId, outcome: TurnOutcome },
    #[serde(rename = "prompt.queued")]
    #[strum(serialize = "prompt.queued")]
    PromptQueued { prompt: QueuedPrompt },
    #[serde(rename = "prompt.dequeued")]
    #[strum(serialize = "prompt.dequeued")]
    PromptDequeued {
        prompt_id: PromptId,
        /// The turn that consumed the prompt. Absent when the prompt was dropped before running.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
    },
    #[serde(rename = "message.started")]
    #[strum(serialize = "message.started")]
    MessageStarted { message: ChatMessage },
    #[serde(rename = "message.block")]
    #[strum(serialize = "message.block")]
    MessageBlock { message_id: MessageId, block: Block },
    #[serde(rename = "message.delta")]
    #[strum(serialize = "message.delta")]
    MessageDelta {
        message_id: MessageId,
        kind: DeltaKind,
        text: String,
    },
    #[serde(rename = "message.finished")]
    #[strum(serialize = "message.finished")]
    MessageFinished { message: ChatMessage },
    #[serde(rename = "message.discarded")]
    #[strum(serialize = "message.discarded")]
    MessageDiscarded { message_id: MessageId },
    #[serde(rename = "tool.started")]
    #[strum(serialize = "tool.started")]
    ToolStarted { run: ToolRun },
    #[serde(rename = "tool.status")]
    #[strum(serialize = "tool.status")]
    ToolStatusChanged { call_id: CallId, status: ToolStatus },
    #[serde(rename = "tool.output")]
    #[strum(serialize = "tool.output")]
    ToolOutput { call_id: CallId, text: String },
    #[serde(rename = "tool.finished")]
    #[strum(serialize = "tool.finished")]
    ToolFinished {
        call_id: CallId,
        status: ToolStatus,
        content: Vec<Block>,
    },
    #[serde(rename = "exec.started")]
    #[strum(serialize = "exec.started")]
    ExecStarted { exec: Exec },
    #[serde(rename = "exec.finished")]
    #[strum(serialize = "exec.finished")]
    ExecFinished {
        exec_id: ExecId,
        status: ExecStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_signal: Option<i32>,
        finished_at: u64,
    },
    #[serde(rename = "approval.requested")]
    #[strum(serialize = "approval.requested")]
    ApprovalRequested { approval: Approval },
    #[serde(rename = "approval.resolved")]
    #[strum(serialize = "approval.resolved")]
    ApprovalResolved {
        approval_id: ApprovalId,
        decision: Decision,
    },
    #[serde(rename = "elicitation.requested")]
    #[strum(serialize = "elicitation.requested")]
    ElicitationRequested { elicitation: Elicitation },
    #[serde(rename = "elicitation.resolved")]
    #[strum(serialize = "elicitation.resolved")]
    ElicitationResolved {
        elicitation_id: ElicitationId,
        action: ElicitationAction,
    },
    #[serde(rename = "plugin.updated")]
    #[strum(serialize = "plugin.updated")]
    PluginUpdated { plugin: PluginInfo },
    #[serde(rename = "plugin.state")]
    #[strum(serialize = "plugin.state")]
    PluginStateChanged {
        plugin: String,
        key: String,
        value: Value,
    },
    /// The set of slash commands changed. Clients should fetch `command.list` again.
    #[serde(rename = "commands.changed")]
    #[strum(serialize = "commands.changed")]
    CommandsChanged,
    #[serde(rename = "notice")]
    #[strum(serialize = "notice")]
    Notice { notice: Notice },
    /// A durable write failed. This event is deliberately volatile: after a restart the session
    /// is again the last state that was fully written to the journal.
    #[serde(rename = "persistence.failed")]
    #[strum(serialize = "persistence.failed")]
    PersistenceFailed { error: String },
    #[serde(rename = "custom")]
    #[strum(serialize = "custom")]
    Custom {
        plugin: String,
        name: String,
        payload: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub at: u64,
    #[serde(flatten)]
    pub event: Event,
}

pub const MAX_LIVE_OUTPUT: usize = 64 * 1024;

pub fn keep_tail(text: &mut String, max: usize) {
    text.drain(..text.ceil_char_boundary(text.len().saturating_sub(max)));
}

impl Event {
    /// Whether the event belongs in the journal. The rest is either superseded by a later
    /// durable event or rebuilt when the session process starts.
    pub fn is_durable(&self) -> bool {
        !matches!(
            self,
            Self::MessageStarted { .. }
                | Self::MessageBlock { .. }
                | Self::MessageDelta { .. }
                | Self::MessageDiscarded { .. }
                | Self::PersistenceFailed { .. }
                | Self::ToolOutput { .. }
                | Self::PluginUpdated { .. }
                | Self::CommandsChanged
                | Self::Custom { .. }
        )
    }

    pub fn kind(&self) -> &'static str {
        self.into()
    }
}
