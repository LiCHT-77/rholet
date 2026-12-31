use anyhow::Result;
use rholet_client::{Endpoint, Live, RpcClient, SessionConnection, Update};
use rholet_protocol::{
    ErrorObject, EventEnvelope, HistoryPage, SessionId, SessionSummary, Snapshot,
    method::{CommandInfo, CreateParams, Empty, session as methods},
};
use serde_json::Value;
use std::time::Duration;
use tokio::{sync::mpsc, task::AbortHandle, time::sleep};

const RETRY: [Duration; 4] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

pub enum Message {
    Snapshot(Box<Snapshot>, RpcClient),
    Event(EventEnvelope),
    History { generation: u64, page: Box<HistoryPage> },
    HistoryFailed { generation: u64, error: String },
    Disconnected(String),
    Stopped,
    Shutdown,
    Sessions(Vec<SessionSummary>),
    Created(SessionId),
    CreateFailed(String),
    Commands(Vec<CommandInfo>),
    Models(Vec<String>),
    Output(String),
    Error(String),
}

pub struct Connection {
    endpoint: Endpoint,
    messages: mpsc::UnboundedSender<Message>,
    follower: AbortHandle,
    command_list: Option<AbortHandle>,
    pub session: SessionId,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.follower.abort();
    }
}

async fn attach(endpoint: &Endpoint, session: &SessionId) -> Result<(SessionConnection, Live)> {
    let session = endpoint.connect().await?.attach(session.as_str()).await?;
    let live = Live::subscribe(&session.rpc).await?;
    Ok((session, live))
}

async fn relay(session: &mut SessionConnection, to: &mpsc::UnboundedSender<Message>) -> Result<bool> {
    while let Some(notification) = session.notifications.recv().await {
        match Update::read(notification)? {
            Some(Update::Event(event)) => to.send(Message::Event(*event))?,
            Some(Update::Lagged) => match Live::subscribe(&session.rpc).await {
                Ok(live) => to.send(Message::Snapshot(Box::new(live.0), session.rpc.clone()))?,
                // The notice that the session closed may be queued behind this one.
                Err(e) if e.code == ErrorObject::DISCONNECTED => {}
                Err(e) => return Err(e.into()),
            },
            Some(Update::Closed) => return Ok(true),
            None => {}
        }
    }
    Ok(false)
}

fn retry_delay(failures: usize) -> Duration {
    RETRY[failures.min(RETRY.len() - 1)]
}

async fn follow(
    endpoint: Endpoint,
    session: SessionId,
    first: Option<SessionConnection>,
    to: mpsc::UnboundedSender<Message>,
) {
    let mut connected = first;
    let mut failures = 0;
    while !to.is_closed() {
        let mut current = match connected.take() {
            Some(current) => current,
            None => match attach(&endpoint, &session).await {
                Ok((current, live)) => {
                    let _ = to.send(Message::Snapshot(Box::new(live.0), current.rpc.clone()));
                    current
                }
                Err(e) => {
                    let _ = to.send(Message::Disconnected(format!("{e:#}")));
                    sleep(retry_delay(failures)).await;
                    failures += 1;
                    continue;
                }
            },
        };
        failures = 0;
        if let Ok(true) = relay(&mut current, &to).await {
            let _ = to.send(Message::Stopped);
            return;
        }
        let _ = to.send(Message::Disconnected("the connection was lost".into()));
        sleep(RETRY[0]).await;
    }
}

impl Connection {
    pub async fn open(
        endpoint: Endpoint,
        session: SessionId,
        messages: mpsc::UnboundedSender<Message>,
    ) -> Result<Self> {
        let (current, live) = attach(&endpoint, &session).await?;
        messages.send(Message::Snapshot(Box::new(live.0), current.rpc.clone()))?;
        let follower = tokio::spawn(follow(
            endpoint.clone(),
            session.clone(),
            Some(current),
            messages.clone(),
        ))
        .abort_handle();
        Ok(Self {
            endpoint,
            messages,
            follower,
            command_list: None,
            session,
        })
    }

    pub fn switch(&mut self, session: SessionId) {
        self.follower.abort();
        self.session = session.clone();
        let task = follow(self.endpoint.clone(), session, None, self.messages.clone());
        self.follower = tokio::spawn(task).abort_handle();
    }

    pub fn list_sessions(&self) {
        let (endpoint, messages) = (self.endpoint.clone(), self.messages.clone());
        tokio::spawn(async move {
            let sessions = async { anyhow::Ok(endpoint.connect().await?.list().await?) }.await;
            messages.send(sessions.map_or_else(|e| Message::Error(format!("{e:#}")), Message::Sessions))
        });
    }

    pub fn create_session(
        &self,
        cwd: String,
        model: Option<String>,
        effort: Option<String>,
        model_from_config: Option<bool>,
        effort_from_config: Option<bool>,
    ) {
        let (endpoint, messages) = (self.endpoint.clone(), self.messages.clone());
        tokio::spawn(async move {
            let created = async {
                anyhow::Ok(
                    endpoint
                        .connect()
                        .await?
                        .create(CreateParams {
                            cwd: Some(cwd),
                            model,
                            effort,
                            model_from_config,
                            effort_from_config,
                            ..Default::default()
                        })
                        .await?,
                )
            };
            messages.send(
                created
                    .await
                    .map_or_else(|e| Message::CreateFailed(format!("{e:#}")), Message::Created),
            )
        });
    }

    pub fn load_history(&self, rpc: &RpcClient, before: rholet_protocol::MessageId, generation: u64) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            match rpc
                .call::<HistoryPage>(
                    methods::HISTORY,
                    rholet_protocol::method::HistoryParams {
                        before: Some(before),
                        limit: None,
                    },
                )
                .await
            {
                Ok(page) => messages.send(Message::History {
                    generation,
                    page: Box::new(page),
                }),
                Err(e) => messages.send(Message::HistoryFailed {
                    generation,
                    error: e.message,
                }),
            }
        });
    }

    /// Only the newest request may answer: an earlier one can belong to the previous session.
    pub fn list_commands(&mut self, rpc: &RpcClient) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        let request = tokio::spawn(async move {
            if let Ok(commands) = rpc.call(methods::COMMAND_LIST, Empty {}).await {
                let _ = messages.send(Message::Commands(commands));
            }
        });
        if let Some(previous) = self.command_list.replace(request.abort_handle()) {
            previous.abort();
        }
    }

    pub fn list_models(&self, rpc: &RpcClient) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            match rpc.call::<Vec<String>>(methods::MODEL_LIST, Empty {}).await {
                Ok(models) => {
                    let _ = messages.send(Message::Models(models));
                }
                Err(e) => {
                    let _ = messages.send(Message::Models(Vec::new()));
                    let _ = messages.send(Message::Error(e.message));
                }
            }
        });
    }

    pub fn set_model(&self, rpc: &RpcClient, model: String) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            let message = match rpc
                .call::<Value>(methods::UPDATE, serde_json::json!({"model": model}))
                .await
            {
                Ok(_) => Message::Output(format!("model set to {model}")),
                Err(e) => Message::Error(e.message),
            };
            let _ = messages.send(message);
        });
    }

    pub fn reload_config(&self, rpc: &RpcClient) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            let message = match rpc.call::<Value>(methods::CONFIG_RELOAD, Empty {}).await {
                Ok(_) => Message::Output("configuration reloaded".into()),
                Err(e) => Message::Error(e.message),
            };
            let _ = messages.send(message);
        });
    }

    pub fn call(&self, rpc: &RpcClient, method: &'static str, params: Value) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            match rpc.call::<Value>(method, params).await {
                Ok(result) => match result["output"].as_str() {
                    Some(output) if !output.is_empty() => messages.send(Message::Output(output.into())),
                    _ => Ok(()),
                },
                Err(e) => messages.send(Message::Error(e.message)),
            }
        });
    }

    pub fn shutdown(&self, rpc: &RpcClient) {
        let (rpc, messages) = (rpc.clone(), self.messages.clone());
        tokio::spawn(async move {
            match rpc.call::<Value>(methods::SHUTDOWN, Empty {}).await {
                Ok(_) => messages.send(Message::Shutdown),
                Err(e) => messages.send(Message::Error(e.message)),
            }
        });
    }

    #[cfg(test)]
    pub fn detached() -> (Self, mpsc::UnboundedReceiver<Message>) {
        let (messages, inbox) = mpsc::unbounded_channel();
        let paths = rholet_store::Paths {
            config_dir: "/nonexistent".into(),
            data_dir: "/nonexistent".into(),
            state_dir: "/nonexistent".into(),
            runtime_dir: "/nonexistent".into(),
        };
        let endpoint = Endpoint::Local(rholet_client::LocalBroker::new(paths, "/nonexistent".into()));
        let follower = tokio::spawn(async {}).abort_handle();
        (
            Self {
                endpoint,
                messages,
                follower,
                command_list: None,
                session: "s".into(),
            },
            inbox,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rholet_client::Wire;
    use rholet_protocol::method::notification;
    use serde_json::json;

    async fn notify(server: &Wire, method: &str) {
        let line = json!({"jsonrpc": "2.0", "method": method, "params": {}}).to_string();
        server.tx.send(line).await.unwrap();
    }

    #[tokio::test]
    async fn a_session_that_closes_while_the_client_catches_up_is_stopped_not_lost() {
        let (near, server) = Wire::pair();
        let (rpc, notifications) = RpcClient::new(near);
        let mut session = SessionConnection {
            id: "s".into(),
            rpc,
            notifications,
        };
        notify(&server, notification::LAGGED).await;
        notify(&server, notification::CLOSED).await;
        drop(server);
        let (messages, _inbox) = mpsc::unbounded_channel();
        assert!(relay(&mut session, &messages).await.unwrap());
    }
}
