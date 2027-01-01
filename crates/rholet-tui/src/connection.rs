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
    use rholet_client::{LocalBroker, Wire};
    use rholet_protocol::{Event, PROTOCOL_VERSION, SessionState, method::notification};
    use rholet_store::{Index, Journal, Paths, SessionLock, paths::create_private_dir};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use tokio::{net::UnixListener, sync::mpsc::UnboundedReceiver};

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

    #[tokio::test]
    async fn a_refused_subscription_is_an_error_instead_of_a_silent_wait() {
        let (near, mut server) = Wire::pair();
        let (rpc, notifications) = RpcClient::new(near);
        let mut session = SessionConnection {
            id: "s".into(),
            rpc,
            notifications,
        };
        notify(&server, notification::LAGGED).await;
        let (messages, _inbox) = mpsc::unbounded_channel();
        let (relayed, ()) = tokio::join!(relay(&mut session, &messages), async {
            let asked = request(&mut server).await;
            let refusal = json!({"jsonrpc": "2.0", "id": asked["id"],
                "error": {"code": -32603, "message": "refused"}});
            server.tx.send(refusal.to_string()).await.unwrap();
            drop(server);
        });
        assert!(relayed.is_err());
    }

    fn state(id: &str) -> Value {
        json!({"seq": 1, "status": "idle", "has_history": false, "state": SessionState::new(
            serde_json::from_value(json!({"id": id, "cwd": "/work", "created_at": 0})).unwrap())})
    }

    async fn request(server: &mut Wire) -> Value {
        let line = server.rx.recv().await.expect("the client is connected");
        serde_json::from_str(&line).unwrap()
    }

    async fn answer(server: &Wire, request: &Value, result: Value) {
        let line = json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string();
        server.tx.send(line).await.unwrap();
    }

    async fn answer_subscribe(server: &mut Wire, id: &str) {
        let subscribe = request(server).await;
        assert_eq!(subscribe["method"], methods::SUBSCRIBE);
        answer(server, &subscribe, state(id)).await;
    }

    /// Running sessions whose processes are played by the test.
    struct Machine {
        dir: std::path::PathBuf,
        paths: Paths,
    }

    struct Running {
        id: &'static str,
        listener: UnixListener,
        _lock: SessionLock,
    }

    impl Machine {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!("rholet-tui-{}-{}", std::process::id(), NEXT.fetch_add(1, Relaxed));
            let dir = std::env::temp_dir().join(name);
            create_private_dir(&dir).unwrap();
            let paths = Paths {
                config_dir: dir.join("config"),
                data_dir: dir.join("data"),
                state_dir: dir.join("state"),
                runtime_dir: dir.join("run"),
            };
            Self { dir, paths }
        }

        fn endpoint(&self) -> Endpoint {
            Endpoint::Local(LocalBroker::new(self.paths.clone(), "/bin/false".into()))
        }

        fn add(&self, id: &str) {
            let summary = json!({"id": id, "cwd": "/work", "created_at": 0, "status": "idle",
                "updated_at": 0, "message_count": 0});
            let index = Index::open(&self.paths).unwrap();
            index.upsert(&serde_json::from_value(summary).unwrap()).unwrap();
        }

        fn run(&self, id: &'static str) -> Running {
            self.add(id);
            create_private_dir(&self.paths.session_dir(&id.into())).unwrap();
            create_private_dir(&self.paths.runtime_dir).unwrap();
            let socket = self.paths.socket_file(&id.into());
            let listener = UnixListener::bind(&socket).unwrap();
            let mut lock = SessionLock::acquire(&self.paths.lock_file(&id.into()))
                .unwrap()
                .unwrap();
            lock.publish(&socket).unwrap();
            Running {
                id,
                listener,
                _lock: lock,
            }
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Running {
        async fn accept(&self) -> Wire {
            let mut server = Wire::from_unix(self.listener.accept().await.unwrap().0);
            let discover = request(&mut server).await;
            assert_eq!(discover["method"], methods::DISCOVER);
            let peer = json!({"version": "test", "protocol": PROTOCOL_VERSION, "methods": []});
            answer(&server, &discover, peer).await;
            answer_subscribe(&mut server, self.id).await;
            server
        }

        async fn open(&self, machine: &Machine) -> (Connection, UnboundedReceiver<Message>, Wire) {
            let (messages, mut inbox) = mpsc::unbounded_channel();
            let opening = Connection::open(machine.endpoint(), self.id.into(), messages);
            let (connection, server) = tokio::join!(opening, self.accept());
            snapshot(&mut inbox, self.id).await;
            (connection.unwrap(), inbox, server)
        }
    }

    async fn snapshot(inbox: &mut UnboundedReceiver<Message>, id: &str) {
        match inbox.recv().await {
            Some(Message::Snapshot(snapshot, _)) => assert_eq!(snapshot.state.meta.id.as_str(), id),
            _ => panic!("the state of {id} comes next"),
        }
    }

    #[tokio::test]
    async fn a_lost_session_is_followed_again_and_a_stopped_one_is_left_alone() {
        let machine = Machine::new();
        let session = machine.run("one");
        let (_connection, mut inbox, server) = session.open(&machine).await;
        let event = json!({"jsonrpc": "2.0", "method": notification::EVENT,
            "params": {"seq": 2, "at": 0, "type": "commands.changed"}});
        server.tx.send(event.to_string()).await.unwrap();
        assert!(matches!(inbox.recv().await, Some(Message::Event(event)) if event.seq == 2));

        drop(server);
        assert!(matches!(inbox.recv().await, Some(Message::Disconnected(_))));
        let mut server = session.accept().await;
        snapshot(&mut inbox, "one").await;

        notify(&server, notification::LAGGED).await;
        answer_subscribe(&mut server, "one").await;
        snapshot(&mut inbox, "one").await;

        notify(&server, notification::CLOSED).await;
        drop(server);
        assert!(matches!(inbox.recv().await, Some(Message::Stopped)));
        let again = tokio::time::timeout(RETRY[0] * 3, session.listener.accept()).await;
        assert!(again.is_err(), "a stopped session was attached again");
    }

    #[tokio::test]
    async fn switching_lets_go_of_the_previous_session() {
        let machine = Machine::new();
        let (one, two) = (machine.run("one"), machine.run("two"));
        let (mut connection, mut inbox, mut previous) = one.open(&machine).await;
        connection.switch("two".into());
        let (_server, released) = tokio::join!(two.accept(), previous.rx.recv());
        assert_eq!(released, None);
        assert_eq!(connection.session.as_str(), "two");
        snapshot(&mut inbox, "two").await;
    }

    #[tokio::test]
    async fn dropping_the_connection_lets_go_of_the_session() {
        let machine = Machine::new();
        let session = machine.run("one");
        let (connection, _inbox, mut server) = session.open(&machine).await;
        drop(connection);
        assert_eq!(server.rx.recv().await, None);
    }

    #[tokio::test]
    async fn repeated_failures_are_retried_less_often() {
        assert_eq!(
            [0, 1, 2, 3, 4, 50].map(|n| retry_delay(n).as_millis()),
            [200, 1000, 2000, 5000, 5000, 5000]
        );

        let machine = Machine::new();
        let (mut connection, mut inbox) = Connection::detached();
        connection.endpoint = machine.endpoint();
        connection.switch("missing".into());
        let mut failed = Vec::new();
        while failed.len() < 3 {
            match inbox.recv().await {
                Some(Message::Disconnected(reason)) => assert!(reason.contains("missing"), "{reason}"),
                _ => panic!("there is no such session"),
            }
            failed.push(tokio::time::Instant::now());
        }
        assert!(failed[2] - failed[1] >= Duration::from_millis(900));
    }

    #[tokio::test]
    async fn every_session_of_the_machine_is_listed() {
        let machine = Machine::new();
        machine.add("one");
        machine.add("two");
        let (mut connection, mut inbox) = Connection::detached();
        connection.endpoint = machine.endpoint();
        connection.list_sessions();
        let Some(Message::Sessions(list)) = inbox.recv().await else {
            panic!("the list comes next")
        };
        let mut ids: Vec<_> = list.iter().map(|session| session.meta.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["one", "two"]);
    }

    #[tokio::test]
    async fn a_new_session_keeps_the_directory_and_the_model_settings() {
        let machine = Machine::new();
        let (mut connection, mut inbox) = Connection::detached();
        connection.endpoint = machine.endpoint();
        let cwd = std::fs::canonicalize(&machine.dir).unwrap();
        let cwd = cwd.to_str().unwrap();
        connection.create_session(
            cwd.into(),
            Some("p/m".into()),
            Some("high".into()),
            Some(true),
            Some(true),
        );
        // The session is recorded before its process, here /bin/false, fails to start.
        assert!(matches!(inbox.recv().await, Some(Message::CreateFailed(_))));
        let id = Index::open(&machine.paths).unwrap().resolve("0").unwrap();
        let (_, events) = Journal::open(&machine.paths.journal_file(&id)).unwrap();
        let Event::SessionCreated { meta: created } = &events[0].event else {
            panic!("a journal starts with its session")
        };
        assert_eq!(created.cwd, cwd);
        assert_eq!(created.model.as_deref(), Some("p/m"));
        assert_eq!(created.effort.as_deref(), Some("high"));
        assert_eq!(created.model_from_config, Some(true));
        assert_eq!(created.effort_from_config, Some(true));
    }

    #[tokio::test]
    async fn only_a_call_that_printed_something_reports_output() {
        let (connection, mut inbox) = Connection::detached();
        let (near, mut server) = Wire::pair();
        let rpc = RpcClient::new(near).0;
        for result in [json!({"output": ""}), json!({}), json!({"output": "done"})] {
            connection.call(&rpc, methods::PROMPT, json!({"text": "/x"}));
            let asked = request(&mut server).await;
            answer(&server, &asked, result).await;
        }
        assert!(matches!(inbox.recv().await, Some(Message::Output(text)) if text == "done"));
    }
}
