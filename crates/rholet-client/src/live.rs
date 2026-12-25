use crate::{Notification, RpcClient};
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
    pub fn read(notification: Notification) -> RpcResult<Option<Self>> {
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
    pub async fn subscribe(rpc: &RpcClient) -> RpcResult<Self> {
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
