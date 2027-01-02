mod clock;
pub mod elicitation;
mod events;
pub mod ids;
pub mod method;
mod records;
pub mod rpc;
mod session;

#[expect(
    clippy::inline_modules,
    reason = "a path of the public API, not a place for code"
)]
pub mod event {
    pub use crate::events::{Event, EventEnvelope, MAX_LIVE_OUTPUT, keep_tail};
    pub use crate::records::DeltaKind;
}

#[expect(
    clippy::inline_modules,
    reason = "a path of the public API, not a place for code"
)]
pub mod state {
    pub use crate::records::{
        Approval, Block, ChatMessage, Decision, Elicitation, ElicitationAction, ElicitationMode, Exec,
        ExecStatus, HistoryPage, ModelMessage, Notice, NoticeLevel, PluginInfo, PluginSource, PluginState,
        QueuedPrompt, Role, SessionMeta, SessionStatus, ToolResult, ToolRun, ToolStatus, TurnOutcome, Usage,
    };
    pub use crate::session::{SessionState, Snapshot};
}

pub use clock::now_ms;
pub use elicitation::{
    REQUIRED_ALTERNATIVE_META, normalize_url, validate_content, validate_message, validate_schema,
};
pub use events::{Event, EventEnvelope, MAX_LIVE_OUTPUT, keep_tail};
pub use ids::{ApprovalId, CallId, ElicitationId, ExecId, MessageId, NoticeId, PromptId, SessionId, TurnId};
pub use method::{EventCursor, PROTOCOL_VERSION, SessionSummary};
pub use records::{
    Approval, Block, ChatMessage, Decision, DeltaKind, Elicitation, ElicitationAction, ElicitationMode, Exec,
    ExecStatus, HistoryPage, ModelMessage, Notice, NoticeLevel, PluginInfo, PluginSource, PluginState,
    QueuedPrompt, Role, SessionMeta, SessionStatus, ToolResult, ToolRun, ToolStatus, TurnOutcome, Usage,
};
pub use rpc::{ErrorObject, Message, RpcId, RpcResult};
pub use session::{SessionState, Snapshot};
