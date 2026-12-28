pub mod elicitation;
pub mod event;
pub mod ids;
pub mod method;
pub mod rpc;
pub mod state;

pub use elicitation::{
    REQUIRED_ALTERNATIVE_META, normalize_url, validate_content, validate_message, validate_schema,
};
pub use event::{DeltaKind, Event, EventEnvelope, MAX_LIVE_OUTPUT, keep_tail};
pub use ids::{ApprovalId, CallId, ElicitationId, ExecId, MessageId, NoticeId, PromptId, SessionId, TurnId};
pub use method::{EventCursor, SessionSummary};
pub use rpc::{ErrorObject, Message, RpcId, RpcResult};
pub use state::*;

pub const PROTOCOL_VERSION: u32 = 6;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
