use crate::rpc;
use crate::wire;
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::join_all;
use rholet_protocol::{
    ErrorObject, Event, EventEnvelope, Message, RpcResult, SessionId, SessionMeta, SessionStatus,
    SessionSummary,
    method::{CreateParams, DiscoverResult, Empty, SessionParams, SessionRef, broker as methods, session},
    now_ms,
    rpc::parse_params,
};
use rholet_store::{Index, Journal, LiveSession, Paths, lock, paths::create_private_dir};
use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{env, fs, io::ErrorKind, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixStream,
    process::Command,
    task,
    time::{Instant, sleep, timeout},
};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const SUMMARY_TIMEOUT: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(10);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartReport {
    Ready,
    Failed(String),
}

#[derive(Clone)]
pub struct LocalBroker {
    paths: Paths,
    exe: PathBuf,
}

impl LocalBroker {
    pub fn new(paths: Paths, exe: PathBuf) -> Self {
        Self { paths, exe }
    }

    async fn index<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Index) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let paths = self.paths.clone();
        task::spawn_blocking(move || f(&Index::open(&paths)?)).await?
    }

    async fn resolve(&self, params: SessionParams) -> Result<SessionId> {
        self.index(move |index| index.resolve(&params.session_id)).await
    }

    fn probe(&self, id: &SessionId) -> Option<LiveSession> {
        lock::probe(&self.paths.lock_file(id))
    }

    async fn indexed(&self) -> Result<Vec<SessionSummary>> {
        let mut sessions = self.index(Index::list).await?;
        for session in &mut sessions {
            if self.probe(&session.meta.id).is_none() {
                session.status = SessionStatus::Stopped;
            } else if session.status == SessionStatus::Stopped {
                session.status = SessionStatus::Idle;
            }
        }
        Ok(sessions)
    }

    pub async fn list(&self) -> Result<Vec<SessionSummary>> {
        let current = self.indexed().await?.into_iter().map(async |indexed| {
            if indexed.status == SessionStatus::Stopped {
                return indexed;
            }
            timeout(SUMMARY_TIMEOUT, self.summary(&indexed.meta.id))
                .await
                .ok()
                .flatten()
                .unwrap_or(indexed)
        });
        let mut sessions = join_all(current).await;
        sessions.sort_by(|a, b| (b.updated_at, &b.meta.id.0).cmp(&(a.updated_at, &a.meta.id.0)));
        Ok(sessions)
    }

    async fn summary(&self, id: &SessionId) -> Option<SessionSummary> {
        let stream = UnixStream::connect(self.probe(id)?.socket).await.ok()?;
        let (client, _notifications) = rpc::RpcClient::new(wire::Wire::from_unix(stream));
        client.call(session::SUMMARY, Empty {}).await.ok()
    }

    pub async fn create(&self, params: CreateParams) -> Result<SessionId> {
        let cwd = match params.cwd {
            Some(cwd) => PathBuf::from(cwd),
            None => env::current_dir()?,
        };
        let cwd = fs::canonicalize(&cwd).with_context(|| format!("cannot open {}", cwd.display()))?;
        ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
        let depth = match params.parent.clone() {
            None => 0,
            Some(parent) => {
                let found = self.index(move |index| index.get(&parent)).await?;
                found.context("the parent session does not exist")?.meta.depth + 1
            }
        };
        let model_from_config = params
            .model
            .as_ref()
            .map(|_| params.model_from_config.unwrap_or(false));
        let effort_from_config = params
            .effort
            .as_ref()
            .map(|_| params.effort_from_config.unwrap_or(false));
        let meta = SessionMeta {
            id: SessionId::generate(),
            cwd: cwd
                .to_str()
                .context("the working directory is not valid UTF-8")?
                .into(),
            created_at: now_ms(),
            title: params.title,
            model: params.model,
            effort: params.effort,
            model_from_config,
            effort_from_config,
            parent: params.parent,
            depth,
        };
        let id = meta.id.clone();
        create_private_dir(&self.paths.session_dir(&id))?;
        let created = EventEnvelope {
            seq: 1,
            at: meta.created_at,
            event: Event::SessionCreated { meta: meta.clone() },
        };
        Journal::open(&self.paths.journal_file(&id))?.0.append(&created)?;
        let summary = SessionSummary {
            status: SessionStatus::Idle,
            updated_at: meta.created_at,
            message_count: 0,
            meta,
            persistence_error: None,
        };
        self.index(move |index| index.upsert(&summary)).await?;
        self.start(&id).await?;
        Ok(id)
    }

    pub async fn start(&self, id: &SessionId) -> Result<PathBuf> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(live) = self.probe(id) {
                return Ok(live.socket);
            }
            match self.spawn(id).await? {
                StartReport::Ready => {}
                // Losing the race for the lock means someone else is starting the session.
                StartReport::Failed(reason) => ensure!(
                    lock::is_held(&self.paths.lock_file(id)),
                    "cannot start the session: {reason}"
                ),
            }
            ensure!(Instant::now() < deadline, "the session did not start in time");
        }
    }

    async fn spawn(&self, id: &SessionId) -> Result<StartReport> {
        let log = self.paths.log_file(id);
        create_private_dir(log.parent().expect("a log file has a directory"))?;
        let log = fs::OpenOptions::new().create(true).append(true).open(&log)?;
        let mut child = Command::new(&self.exe)
            .args(["session-host", id.as_str()])
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .with_context(|| format!("cannot run {}", self.exe.display()))?;
        let mut line = String::new();
        let mut stdout = BufReader::new(child.stdout.take().expect("piped"));
        timeout(START_TIMEOUT, stdout.read_line(&mut line))
            .await
            .context("the session process did not report in time")??;
        serde_json::from_str(&line).with_context(|| {
            format!(
                "the session process died; see {}",
                self.paths.log_file(id).display()
            )
        })
    }

    pub async fn connect(&self, id: &SessionId) -> Result<wire::Wire> {
        for _ in 0..3 {
            match UnixStream::connect(self.start(id).await?).await {
                Ok(stream) => return Ok(wire::Wire::from_unix(stream)),
                Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                    sleep(POLL * 10).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("the session keeps refusing connections")
    }

    pub async fn stop(&self, id: &SessionId) -> Result<()> {
        let Some(live) = self.probe(id) else { return Ok(()) };
        let stopped = async {
            if let Ok(stream) = UnixStream::connect(&live.socket).await {
                let (client, _notifications) = rpc::RpcClient::new(wire::Wire::from_unix(stream));
                let _ = client.call::<Value>(session::SHUTDOWN, Empty {}).await;
            }
            while self.probe(id).is_some() {
                sleep(POLL).await;
            }
        };
        if timeout(STOP_TIMEOUT, stopped).await.is_err() {
            let pid = Pid::from_raw(live.pid as i32).context("invalid pid")?;
            kill_process(pid, Signal::KILL)?;
        }
        Ok(())
    }

    async fn children(&self, id: &SessionId) -> Result<Vec<SessionSummary>> {
        let mut sessions = self.indexed().await?;
        sessions.retain(|s| s.meta.parent.as_ref() == Some(id));
        Ok(sessions)
    }

    pub async fn stop_children(&self, id: &SessionId) -> Result<()> {
        for child in self.children(id).await? {
            self.stop(&child.meta.id).await?;
        }
        Ok(())
    }

    pub async fn delete(&self, id: &SessionId) -> Result<()> {
        self.stop(id).await?;
        for child in self.children(id).await? {
            Box::pin(self.delete(&child.meta.id)).await?;
        }
        match fs::remove_dir_all(self.paths.session_dir(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let _ = fs::remove_file(self.paths.log_file(id));
        let id = id.clone();
        self.index(move |index| index.delete(&id)).await
    }

    async fn handle(&self, method: String, params: Value) -> RpcResult {
        fn done(value: impl Serialize) -> RpcResult {
            serde_json::to_value(value).map_err(ErrorObject::internal)
        }
        let failed = |e: anyhow::Error| ErrorObject::internal(format!("{e:#}"));
        let target = async |params| {
            let params = parse_params(params)?;
            self.resolve(params)
                .await
                .map_err(|e| ErrorObject::not_found(e.to_string()))
        };
        match method.as_str() {
            methods::DISCOVER => done(DiscoverResult::new(methods::ALL)),
            methods::LIST => done(self.list().await.map_err(failed)?),
            methods::CREATE => {
                let session_id = self.create(parse_params(params)?).await.map_err(failed)?;
                done(SessionRef { session_id })
            }
            methods::START => {
                let session_id = target(params).await?;
                self.start(&session_id).await.map_err(failed)?;
                done(SessionRef { session_id })
            }
            methods::STOP => done(self.stop(&target(params).await?).await.map_err(failed)?),
            methods::DELETE => done(self.delete(&target(params).await?).await.map_err(failed)?),
            methods::ATTACH => Err(ErrorObject::new(
                ErrorObject::INVALID_REQUEST,
                "sessions.attach takes over the connection and cannot be part of a batch or a notification",
            )),
            _ => Err(ErrorObject::method_not_found(&method)),
        }
    }

    pub async fn serve(&self, mut wire: wire::Wire) {
        while let Some(line) = wire.rx.recv().await {
            if let Ok(Message::Request { id, method, params }) = Message::parse(&line)
                && method == methods::ATTACH
            {
                let opened = async {
                    let params = parse_params(params)?;
                    let session = self
                        .resolve(params)
                        .await
                        .map_err(|e| ErrorObject::not_found(e.to_string()))?;
                    let wire = self
                        .connect(&session)
                        .await
                        .map_err(|e| ErrorObject::internal(format!("{e:#}")))?;
                    Ok::<_, ErrorObject>((session, wire))
                }
                .await;
                let (result, session) = match opened {
                    Ok((session_id, wire)) => (
                        serde_json::to_value(SessionRef { session_id }).map_err(ErrorObject::internal),
                        Some(wire),
                    ),
                    Err(e) => (Err(e), None),
                };
                if wire
                    .tx
                    .send(Message::Response { id, result }.to_line())
                    .await
                    .is_err()
                {
                    return;
                }
                if let Some(session) = session {
                    return wire.bridge(session).await;
                }
                continue;
            }
            let reply = rpc::answer(&line, |method, params| self.handle(method, params)).await;
            if let Some(reply) = reply
                && wire.tx.send(reply).await.is_err()
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalBroker, POLL};
    use crate::wire;
    use rholet_protocol::{Message, SessionId, SessionStatus, SessionSummary, method::session};
    use rholet_store::{Paths, SessionLock, paths::create_private_dir};
    use serde_json::{Value, json};
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, process::ExitStatusExt},
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::{
        net::UnixListener,
        process::Command,
        time::{Instant, sleep, timeout},
    };

    struct Machine {
        dir: tempfile::TempDir,
        broker: LocalBroker,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let at = |name: &str| dir.path().join(name);
            let paths = Paths {
                config_dir: at("c"),
                data_dir: at("d"),
                state_dir: at("s"),
                runtime_dir: at("r"),
            };
            let broker = LocalBroker::new(paths, at("rh"));
            Self { dir, broker }
        }

        fn summary(id: &str, parent: Option<&str>, status: SessionStatus) -> SessionSummary {
            let meta = json!({"id": id, "cwd": "/", "created_at": 1, "depth": 0, "parent": parent});
            SessionSummary {
                meta: serde_json::from_value(meta).unwrap(),
                status,
                updated_at: 1,
                message_count: 0,
                persistence_error: None,
            }
        }

        async fn index(&self, id: &str, parent: Option<&str>, status: SessionStatus) {
            let summary = Self::summary(id, parent, status);
            self.broker
                .index(move |index| index.upsert(&summary))
                .await
                .unwrap();
        }

        fn lock(&self, id: &str) -> SessionLock {
            let file = self.broker.paths.lock_file(&id.into());
            create_private_dir(file.parent().unwrap()).unwrap();
            SessionLock::acquire(&file).unwrap().unwrap()
        }

        fn socket(&self, id: &str) -> PathBuf {
            self.dir.path().join(format!("{id}.sock"))
        }

        /// A session process that reports itself as idle and ends when it is asked to.
        fn run(&self, id: &str) {
            let mut lock = self.lock(id);
            let listener = UnixListener::bind(self.socket(id)).unwrap();
            lock.publish(&self.socket(id)).unwrap();
            let summary = Self::summary(id, None, SessionStatus::Idle);
            tokio::spawn(async move {
                loop {
                    let mut wire = wire::Wire::from_unix(listener.accept().await.unwrap().0);
                    while let Some(line) = wire.rx.recv().await {
                        let Ok(Message::Request { id, method, .. }) = Message::parse(&line) else {
                            panic!("{line}");
                        };
                        if method == session::SHUTDOWN {
                            drop(lock);
                            return;
                        }
                        let result = Ok(json!(summary));
                        let reply = Message::Response { id, result };
                        wire.tx.send(reply.to_line()).await.unwrap();
                    }
                }
            });
        }

        fn is_running(&self, id: &str) -> bool {
            self.broker.probe(&id.into()).is_some()
        }
    }

    async fn ask(broker: &LocalBroker, line: Value) -> Value {
        let (mut near, far) = wire::Wire::pair();
        let broker = broker.clone();
        tokio::spawn(async move { broker.serve(far).await });
        near.tx.send(line.to_string()).await.unwrap();
        serde_json::from_str(&near.rx.recv().await.unwrap()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_does_not_react_is_killed() {
        let machine = Machine::new();
        let mut process = Command::new("sleep")
            .arg("1000")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let _lock = machine.lock("s");
        let _never_accepts = UnixListener::bind(machine.socket("s")).unwrap();
        let live = json!({"pid": process.id(), "socket": machine.socket("s")});
        fs::write(machine.broker.paths.lock_file(&"s".into()), live.to_string()).unwrap();

        timeout(Duration::from_secs(60), machine.broker.stop(&"s".into()))
            .await
            .expect("stopping ends")
            .unwrap();
        assert_eq!(process.wait().await.unwrap().signal(), Some(9));
    }

    #[tokio::test]
    async fn stopping_the_children_leaves_other_sessions_alone() {
        let machine = Machine::new();
        machine.index("child", Some("parent"), SessionStatus::Idle).await;
        machine.index("ended", Some("parent"), SessionStatus::Idle).await;
        machine.index("other", None, SessionStatus::Idle).await;
        machine.run("child");
        machine.run("other");
        machine.broker.stop_children(&"parent".into()).await.unwrap();
        assert!(!machine.is_running("child"));
        assert!(machine.is_running("other"));
    }

    #[tokio::test]
    async fn a_running_session_is_not_stopped_because_a_rebuilt_index_says_so() {
        let machine = Machine::new();
        machine
            .index("child", Some("parent"), SessionStatus::Stopped)
            .await;
        machine.run("child");
        assert_eq!(
            machine.broker.list().await.unwrap()[0].status,
            SessionStatus::Idle
        );
        machine.broker.stop_children(&"parent".into()).await.unwrap();
        assert!(!machine.is_running("child"));
        assert_eq!(
            machine.broker.list().await.unwrap()[0].status,
            SessionStatus::Stopped
        );
    }

    #[tokio::test]
    async fn starting_waits_for_another_client_that_is_starting_the_session() {
        let machine = Machine::new();
        let started = machine.dir.path().join("started");
        fs::write(
            &machine.broker.exe,
            format!(
                "#!/bin/sh\necho >> {}\necho '{{\"failed\":\"the session is already running\"}}'\n",
                started.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&machine.broker.exe, fs::Permissions::from_mode(0o755)).unwrap();
        let mut lock = machine.lock("s");
        let broker = machine.broker.clone();
        let starting = tokio::spawn(async move { broker.start(&"s".into()).await });
        while !starting.is_finished() && fs::read(&started).unwrap_or_default().len() < 2 {
            sleep(POLL).await;
        }
        lock.publish(Path::new("/x.sock")).unwrap();
        assert_eq!(starting.await.unwrap().unwrap(), Path::new("/x.sock"));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_session_that_may_be_closing_is_tried_again() {
        let machine = Machine::new();
        let mut lock = machine.lock("s");
        let id = SessionId::from("s");
        let error = async || machine.broker.connect(&id).await.err().unwrap().to_string();

        lock.publish(&machine.socket("s")).unwrap();
        let before = Instant::now();
        assert_eq!(error().await, "the session keeps refusing connections");
        assert!(before.elapsed() >= Duration::from_millis(200));

        lock.publish(&machine.dir.path().join("x".repeat(200))).unwrap();
        let before = Instant::now();
        assert!(error().await.contains("SUN_LEN"));
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn a_session_whose_files_are_gone_can_still_be_deleted() {
        let machine = Machine::new();
        machine.index("s", None, SessionStatus::Stopped).await;
        machine.broker.delete(&"s".into()).await.unwrap();
        assert_eq!(machine.broker.list().await.unwrap(), []);
    }

    #[tokio::test]
    async fn a_session_whose_files_cannot_be_deleted_stays_in_the_list() {
        let machine = Machine::new();
        machine.index("s", None, SessionStatus::Stopped).await;
        create_private_dir(&machine.broker.paths.sessions_dir()).unwrap();
        fs::write(machine.broker.paths.session_dir(&"s".into()), "not a directory").unwrap();
        assert!(machine.broker.delete(&"s".into()).await.is_err());
        assert_eq!(machine.broker.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sessions_are_started_by_prefix_and_cannot_be_attached_to_in_a_batch() {
        let machine = Machine::new();
        machine.index("abc1", None, SessionStatus::Idle).await;
        machine.run("abc1");
        let request = |method: &str| json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {"session_id": "abc"}});
        assert_eq!(
            ask(&machine.broker, request("sessions.start")).await,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"session_id": "abc1"}})
        );
        let refused = ask(&machine.broker, json!([request("sessions.attach")])).await;
        assert_eq!(refused[0]["error"]["code"], -32600);
    }
}
