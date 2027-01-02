use crate::rpc;
use rholet_protocol::{
    ErrorObject, EventEnvelope, RpcResult, Snapshot,
    method::{Empty, notification, session},
};

pub struct Live(pub Snapshot);

#[derive(Debug, PartialEq)]
pub enum Update {
    Event(Box<EventEnvelope>),
    Lagged,
    Closed,
}

impl Update {
    pub fn read(notification: rpc::Notification) -> RpcResult<Option<Self>> {
        Ok(match notification.method.as_str() {
            notification::EVENT => Some(Self::Event(Box::new(
                serde_json::from_value(notification.params).map_err(ErrorObject::internal)?,
            ))),
            notification::LAGGED => Some(Self::Lagged),
            notification::CLOSED => Some(Self::Closed),
            _ => None,
        })
    }
}

impl Live {
    pub async fn subscribe(rpc: &rpc::RpcClient) -> RpcResult<Self> {
        rpc.call(session::SUBSCRIBE, Empty {}).await.map(Self)
    }

    pub fn apply(&mut self, event: &EventEnvelope) {
        if event.seq > self.0.seq {
            self.0.state.apply(&event.event);
            self.0.seq = event.seq;
            self.0.status = self.0.state.status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Live;
    use rholet_protocol::{SessionState, SessionStatus, Snapshot};
    use serde_json::json;

    #[test]
    fn an_event_already_in_the_snapshot_is_not_applied_again() {
        let meta =
            serde_json::from_value(json!({"id": "s", "cwd": "/", "created_at": 1, "depth": 0})).unwrap();
        let mut live = Live(Snapshot {
            seq: 5,
            status: SessionStatus::Idle,
            state: SessionState::new(meta),
            has_history: false,
            history_before: None,
        });
        let notice = |seq: u64| {
            serde_json::from_value(json!({"seq": seq, "at": 1, "type": "notice",
                "notice": {"id": seq.to_string(), "level": "info", "source": "t", "text": "x", "created_at": 1}}))
            .unwrap()
        };
        for seq in [4, 5, 6, 6, 8] {
            live.apply(&notice(seq));
        }
        let applied: Vec<_> = live.0.state.notices.iter().map(|n| n.id.as_str()).collect();
        assert_eq!((applied, live.0.seq), (vec!["6", "8"], 8));
    }
}
