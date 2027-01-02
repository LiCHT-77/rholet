use crate::wire;
use rholet_protocol::{ErrorObject, Message, RpcId, RpcResult, method::notification};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

#[derive(Default)]
struct Pending {
    next: i64,
    closed: bool,
    calls: HashMap<i64, oneshot::Sender<RpcResult>>,
}

#[derive(Clone)]
pub struct RpcClient {
    tx: mpsc::Sender<String>,
    pending: Arc<Mutex<Pending>>,
}

fn disconnected() -> ErrorObject {
    ErrorObject::new(ErrorObject::DISCONNECTED, "the connection closed")
}

const MAX_QUEUED_NOTIFICATIONS: usize = 1024;

impl RpcClient {
    pub fn new(mut wire: wire::Wire) -> (Self, mpsc::Receiver<Notification>) {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (notify, notifications) = mpsc::channel(MAX_QUEUED_NOTIFICATIONS);
        let calls = pending.clone();
        tokio::spawn(async move {
            let lagging = Arc::new(AtomicBool::new(false));
            while let Some(line) = wire.rx.recv().await {
                match Message::parse(&line) {
                    Ok(Message::Response {
                        id: RpcId::Number(id),
                        result,
                    }) => {
                        if let Some(reply) = calls.lock().unwrap().calls.remove(&id) {
                            let _ = reply.send(result);
                        }
                    }
                    Ok(Message::Notification { method, params }) => {
                        if lagging.load(Ordering::Relaxed) {
                            continue;
                        }
                        if notify.try_send(Notification { method, params }).is_err()
                            && !lagging.swap(true, Ordering::Relaxed)
                        {
                            let marker = Notification {
                                method: notification::LAGGED.into(),
                                params: Value::Object(Default::default()),
                            };
                            let (notify, lagging) = (notify.clone(), lagging.clone());
                            tokio::spawn(async move {
                                let _ = notify.send(marker).await;
                                lagging.store(false, Ordering::Relaxed);
                            });
                        }
                    }
                    other => tracing::warn!("unexpected message: {other:?}"),
                }
            }
            let mut pending = calls.lock().unwrap();
            pending.closed = true;
            pending.calls.clear();
        });
        (Self { tx: wire.tx, pending }, notifications)
    }

    pub async fn call<R: DeserializeOwned>(&self, method: &str, params: impl Serialize) -> RpcResult<R> {
        let params = serde_json::to_value(params).map_err(ErrorObject::invalid_params)?;
        let (reply, answer) = oneshot::channel();
        let id = {
            let mut pending = self.pending.lock().unwrap();
            if pending.closed {
                return Err(disconnected());
            }
            pending.next += 1;
            let id = pending.next;
            pending.calls.insert(id, reply);
            id
        };
        let request = Message::Request {
            id: RpcId::Number(id),
            method: method.into(),
            params,
        };
        self.tx
            .send(request.to_line())
            .await
            .map_err(|_| disconnected())?;
        let value = answer.await.map_err(|_| disconnected())??;
        serde_json::from_value(value).map_err(ErrorObject::internal)
    }
}

pub async fn answer<F>(line: &str, handler: impl Fn(String, Value) -> F) -> Option<String>
where
    F: Future<Output = RpcResult>,
{
    async fn one<F>(value: Value, handler: &impl Fn(String, Value) -> F) -> Option<Message>
    where
        F: Future<Output = RpcResult>,
    {
        match Message::from_value(value) {
            Ok(Message::Request { id, method, params }) => Some(Message::Response {
                id,
                result: handler(method, params).await,
            }),
            Ok(Message::Notification { method, params }) => {
                let _ = handler(method, params).await;
                None
            }
            Ok(Message::Response { .. }) => None,
            Err(e) => Some(Message::Response {
                id: RpcId::Null,
                result: Err(e),
            }),
        }
    }
    let error = |code, message: String| {
        let result = Err(ErrorObject::new(code, message));
        Some(
            Message::Response {
                id: RpcId::Null,
                result,
            }
            .to_line(),
        )
    };
    match serde_json::from_str(line) {
        Err(e) => error(ErrorObject::PARSE, e.to_string()),
        Ok(Value::Array(batch)) if batch.is_empty() => {
            error(ErrorObject::INVALID_REQUEST, "empty batch".into())
        }
        Ok(Value::Array(batch)) => {
            let mut answers = Vec::new();
            for value in batch {
                answers.extend(one(value, &handler).await.map(|m| m.to_value()));
            }
            (!answers.is_empty()).then(|| Value::Array(answers).to_string())
        }
        Ok(value) => one(value, &handler).await.map(|m| m.to_line()),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_QUEUED_NOTIFICATIONS, RpcClient, answer};
    use crate::wire;
    use rholet_protocol::{ErrorObject, Message, method::notification};
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::{task, time};

    async fn ask(line: &str) -> Option<Value> {
        let handler = |method: String, params: Value| async move {
            match method.as_str() {
                "echo" => Ok(params),
                _ => Err(ErrorObject::method_not_found(&method)),
            }
        };
        answer(line, handler)
            .await
            .map(|l| serde_json::from_str(&l).unwrap())
    }

    #[tokio::test]
    async fn answers_batches_and_stays_silent_on_notifications() {
        let batch =
            r#"[{"jsonrpc":"2.0","id":1,"method":"echo","params":[1]},{"jsonrpc":"2.0","method":"echo"},7]"#;
        let replies = ask(batch).await.unwrap();
        assert_eq!(replies[0], json!({"jsonrpc": "2.0", "id": 1, "result": [1]}));
        assert_eq!(replies[1]["error"]["code"], -32600);
        assert_eq!(replies.as_array().unwrap().len(), 2);
        assert_eq!(ask(r#"{"jsonrpc":"2.0","method":"echo"}"#).await, None);
        assert_eq!(ask("[]").await.unwrap()["error"]["code"], -32600);
        assert_eq!(ask("{").await.unwrap()["error"]["code"], -32700);
        assert_eq!(
            ask(r#"{"jsonrpc":"2.0","id":"a","method":"x"}"#).await.unwrap()["error"]["code"],
            -32601
        );
    }

    #[tokio::test]
    async fn calls_fail_once_the_peer_is_gone() {
        let (near, far) = wire::Wire::pair();
        let (client, _) = RpcClient::new(near);
        let (result, ()) = tokio::join!(client.call::<Value>("x", ()), async {
            task::yield_now().await;
            drop(far);
        });
        assert_eq!(result.unwrap_err().code, -32003);
        assert_eq!(
            client.call::<Value>("x", ()).await.unwrap_err().code,
            ErrorObject::DISCONNECTED
        );
    }

    #[tokio::test]
    async fn a_slow_consumer_is_told_that_notifications_were_dropped() {
        let (near, far) = wire::Wire::pair();
        let (_client, mut notifications) = RpcClient::new(near);
        let sent = MAX_QUEUED_NOTIFICATIONS + 100;
        let writer = tokio::spawn(async move {
            for i in 0..sent {
                let notification = Message::Notification {
                    method: "test".into(),
                    params: json!([i]),
                };
                far.tx.send(notification.to_line()).await.unwrap();
            }
        });
        writer.await.unwrap();
        time::sleep(Duration::from_millis(100)).await;

        let (mut regular, mut lagged) = (0, 0);
        while let Some(notification) = notifications.recv().await {
            if notification.method == notification::LAGGED {
                lagged += 1;
            } else {
                regular += 1;
            }
        }
        assert!(lagged > 0, "regular={regular} lagged={lagged}");
        assert!(regular < sent, "regular={regular} sent={sent}");
    }
}
