use crate::{
    hub::{Hub, Outbox},
    plugins::load_config,
    session::{CommandResult, Session, write_index},
    telemetry::Telemetry,
};
use anyhow::{Context, Result, bail};
use rholet_client::{LocalBroker, Wire, broker::StartReport, rpc::answer};
use rholet_plugin::Activate;
use rholet_protocol::{
    Decision, ErrorObject, Event, Message, RpcResult, SessionId, ToolStatus, TurnId, TurnOutcome,
    method::{
        CommandParams, DiscoverResult, EventsParams, HistoryParams, PluginCallParams, PluginParams,
        WaitParams, WaitResult, session as methods,
    },
    rpc::parse_params,
};
use rholet_store::{Journal, Paths, SessionLock, journal::fold, paths::create_runtime_dir};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs,
    future::pending,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{Notify, Semaphore, mpsc},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const MAX_IN_FLIGHT: u32 = 64;
const INDEX_INTERVAL: Duration = Duration::from_millis(200);
const FAREWELL_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run(paths: Paths, id: SessionId, exe: PathBuf) -> Result<()> {
    let report = |report: &StartReport| {
        let mut stdout = std::io::stdout();
        let _ = writeln!(stdout, "{}", json!(report));
        let _ = stdout.flush();
    };
    match open(paths, &id, exe) {
        Ok((session, listener, resumed, lock)) => {
            report(&StartReport::Ready);
            serve(session, listener, resumed, lock).await;
            Ok(())
        }
        Err(e) => {
            report(&StartReport::Failed(format!("{e:#}")));
            Err(e)
        }
    }
}

type Opened = (Arc<Session>, UnixListener, Option<TurnId>, SessionLock);

fn open(paths: Paths, id: &SessionId, exe: PathBuf) -> Result<Opened> {
    // Fails only for a process that already leads its group, and then there is nothing to leave.
    let _ = rustix::process::setsid();
    let Some(mut lock) = SessionLock::acquire(&paths.lock_file(id))? else {
        bail!("the session is already running")
    };
    let (journal, events) = Journal::open(&paths.journal_file(id))?;
    let state = fold(&events).context("the journal does not start with session.created")?;
    let (config, _) = load_config(&paths, state.meta.cwd.as_ref())?;
    let last = events.last().expect("a folded journal has events");

    let (flushes, due) = tokio::sync::mpsc::unbounded_channel();
    let telemetry = Telemetry::open(&paths.telemetry_file(id));
    let session = Arc::new(Session {
        hub: Hub::new(state, journal, last),
        broker: LocalBroker::new(paths.clone(), exe),
        config: Arc::new(config).into(),
        specs: Default::default(),
        registry: Default::default(),
        host: Default::default(),
        loading: Default::default(),
        reload_lock: Default::default(),
        turn: Default::default(),
        submissions: Mutex::new((0, 0, CancellationToken::new())),
        work: Notify::new(),
        approvals: Default::default(),
        elicitations: Default::default(),
        streams: Default::default(),
        outputs: Default::default(),
        connections: Default::default(),
        mcp: Default::default(),
        execs: Default::default(),
        event_lanes: Default::default(),
        context_cover: Default::default(),
        flushes,
        listening: Notify::new(),
        shutdown: CancellationToken::new(),
        telemetry,
        paths,
    });
    tokio::spawn(session.clone().publish_outputs(due));
    session.refresh_catalog()?;
    session.apply_config_defaults().map_err(|e| anyhow::anyhow!(e))?;
    let resumed = recover(&session);
    session.recover_execs();

    create_runtime_dir(&session.paths.runtime_dir)?;
    let socket = session.paths.socket_file(id);
    let _ = fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("cannot listen on {}", socket.display()))?;
    lock.publish(&socket)?;
    Ok((session, listener, resumed, lock))
}

const NEVER_RAN: &str = "the session process stopped before this ran";

fn recover(session: &Session) -> Option<TurnId> {
    let state = session.hub.snapshot().state;
    // Only these can resume. A call made by a script ended with the script.
    let resumable: Vec<_> = session.open_calls().into_iter().map(|call| call.id).collect();
    let mut waiting = false;
    for approval in &state.approvals {
        let call = approval.call_id.as_ref().and_then(|id| state.tool(id));
        if state.turn.is_some()
            && call.is_some_and(|run| {
                run.status == ToolStatus::AwaitingApproval && resumable.contains(&run.call_id)
            })
        {
            waiting = true;
        } else {
            let approval_id = approval.id.clone();
            let _ = session.hub.commit(Event::ApprovalResolved {
                approval_id,
                decision: Decision::Deny,
            });
        }
    }
    for elicitation in &state.elicitations {
        let _ = session.hub.commit(Event::ElicitationResolved {
            elicitation_id: elicitation.id.clone(),
            action: rholet_protocol::ElicitationAction::Cancel,
        });
    }
    for run in state.tools.iter().filter(|run| !run.status.is_finished()) {
        let reason = if run.status == ToolStatus::Running {
            "the session process stopped while this ran, so its effects are unknown"
        } else if !resumable.contains(&run.call_id) {
            NEVER_RAN
        } else {
            continue;
        };
        let _ = session.finish_tool(&run.call_id, ToolStatus::Interrupted, vec![text_block(reason)]);
    }
    let turn_id = state.turn?;
    if waiting {
        return Some(turn_id);
    }
    session.settle_calls(ToolStatus::Interrupted, NEVER_RAN);
    let finished = session.hub.commit(Event::TurnFinished {
        turn_id: turn_id.clone(),
        outcome: TurnOutcome::Interrupted,
    });
    if finished.is_ok() {
        let started_ms = state
            .messages
            .iter()
            .filter(|message| message.turn_id.as_ref() == Some(&turn_id))
            .map(|message| message.created_at)
            .min()
            .map(|started| started as f64);
        session.telemetry.record_interrupted_turn(&turn_id, started_ms);
    }
    None
}

fn text_block(text: &str) -> rholet_protocol::Block {
    rholet_protocol::Block::Text { text: text.into() }
}

async fn serve(session: Arc<Session>, listener: UnixListener, resumed: Option<TurnId>, lock: SessionLock) {
    let shutdown = session.shutdown.clone();
    let turns = tokio::spawn(session.clone().run_turns(resumed));
    let index = tokio::spawn(keep_index(session.clone()));
    session.dispatch_events();
    if session
        .available()
        .iter()
        .any(|spec| spec.manifest.activate == Activate::Startup)
    {
        let session = session.clone();
        tokio::spawn(async move { session.activate_startup().await });
    }
    tokio::spawn({
        // Left behind when the previous process crashed.
        let session = session.clone();
        async move { session.stop_children().await }
    });
    let mut terminate = signal(SignalKind::terminate()).expect("signals can be handled");
    let mut interrupt = signal(SignalKind::interrupt()).expect("signals can be handled");
    let mut connections = JoinSet::new();
    let farewell = CancellationToken::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(connection(session.clone(), stream, farewell.clone()));
                }
                Err(e) => {
                    tracing::error!("cannot accept a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next() => {}
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            () = shutdown.cancelled() => break,
        }
    }
    shutdown.cancel();
    turns.abort();
    if let Err(e) = index.await {
        tracing::error!("the index updater stopped unexpectedly: {e}");
    }
    session.close_mcp().await;
    session.unload_all().await;
    session.stop_children().await;
    session.stop_execs().await;
    session.hub.freeze();
    let _ = fs::remove_file(
        session
            .paths
            .socket_file(&session.hub.read(|s| s.meta.id.clone())),
    );
    farewell.cancel();
    if let Err(e) = write_index(session).await {
        tracing::error!("cannot update the index: {e:#}");
    }
    // Nothing is written to the session any more, so a new process need not wait for slow clients.
    drop(lock);
    let _ = timeout(FAREWELL_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}

async fn keep_index(session: Arc<Session>) {
    loop {
        tokio::select! {
            _ = session.hub.index_dirty.notified() => {}
            () = session.shutdown.cancelled() => break,
        }
        if session.shutdown.is_cancelled() {
            break;
        }
        if let Err(e) = write_index(session.clone()).await {
            tracing::error!("cannot update the index: {e:#}");
        }
        tokio::select! {
            _ = tokio::time::sleep(INDEX_INTERVAL) => {}
            () = session.shutdown.cancelled() => break,
        }
    }
}

async fn connection(session: Arc<Session>, stream: UnixStream, farewell: CancellationToken) {
    let (read, write) = stream.into_split();
    let (Wire { tx, rx }, written) = Wire::with_writer(read, write);
    let outbox = Arc::new(Outbox::default());
    let writer = {
        let outbox = outbox.clone();
        async move {
            while let Some(line) = outbox.next().await {
                if tx.send(line).await.is_err() {
                    return;
                }
            }
            drop(tx);
            let _ = written.await;
        }
    };
    tokio::select! {
        () = writer => {}
        () = async {
            tokio::join!(answer_requests(session, rx, &outbox), async {
                farewell.cancelled().await;
                outbox.close();
            });
            pending().await
        } => {}
    }
}

async fn answer_requests(session: Arc<Session>, mut requests: mpsc::Receiver<String>, outbox: &Arc<Outbox>) {
    let in_flight = Arc::new(Semaphore::new(MAX_IN_FLIGHT as usize));
    while let Some(line) = requests.recv().await {
        let permit = in_flight
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore stays open");
        if let Ok(Message::Request { id, method, .. }) = Message::parse(&line)
            && method == methods::SUBSCRIBE
        {
            session.hub.subscribe(outbox, |snapshot| {
                Message::Response {
                    id,
                    result: Ok(json!(snapshot)),
                }
                .to_line()
            });
            continue;
        }
        let (session, outbox) = (session.clone(), outbox.clone());
        tokio::spawn(async move {
            let handler = |method, params| handle(session.clone(), outbox.clone(), method, params);
            if let Some(reply) = answer(&line, handler).await {
                outbox.reply(reply);
            }
            drop(permit);
        });
    }
    // The client stopped sending but may still be reading.
    let _ = in_flight.acquire_many(MAX_IN_FLIGHT).await;
    if !outbox.is_subscribed() {
        outbox.close();
    }
}

fn done(value: impl Serialize) -> RpcResult {
    serde_json::to_value(value).map_err(ErrorObject::internal)
}

async fn handle(session: Arc<Session>, outbox: Arc<Outbox>, method: String, params: Value) -> RpcResult {
    match method.as_str() {
        methods::DISCOVER => done(DiscoverResult::new(methods::ALL)),
        methods::GET => done(session.hub.snapshot()),
        methods::HISTORY => {
            let params: HistoryParams = parse_params(params)?;
            match session.hub.history(params.before.as_ref(), params.limit) {
                Some(page) => done(page),
                None => Err(ErrorObject::invalid_params(
                    "before does not name a message in this session",
                )),
            }
        }
        methods::EVENTS => {
            let params: EventsParams = parse_params(params)?;
            match session.hub.events_after(params.after, params.limit) {
                Ok(page) => done(page),
                Err(error) => Err(ErrorObject::internal(error)),
            }
        }
        methods::SUMMARY => done(session.hub.summary()),
        methods::SUBSCRIBE => Err(ErrorObject::new(
            ErrorObject::INVALID_REQUEST,
            "session.subscribe cannot be part of a batch or a notification",
        )),
        methods::UNSUBSCRIBE => {
            outbox.unsubscribe();
            done(Value::Null)
        }
        methods::PROMPT => done(session.prompt(parse_params(params)?).await?),
        methods::CANCEL => {
            let params: rholet_protocol::method::CancelParams = parse_params(params)?;
            done(json!({"cancelled": session.cancel(params.clear_queue).map_err(ErrorObject::internal)?}))
        }
        methods::UPDATE => done(session.update(parse_params(params)?)?),
        methods::CONFIG_RELOAD => done(session.reload_config().await?),
        methods::WAIT => {
            let params: WaitParams = parse_params(params)?;
            let persistence_failure = |error: &str| {
                Some(WaitResult {
                    outcome: Some(TurnOutcome::Failed {
                        error: format!("the session journal is unusable: {error}"),
                    }),
                    text: None,
                    turn_id: None,
                })
            };
            let result = match params.prompt_id {
                None => {
                    session
                        .hub
                        .wait_for(|s| {
                            if let Some(error) = &s.persistence_error {
                                return persistence_failure(error);
                            }
                            (s.status() == rholet_protocol::SessionStatus::Idle).then(|| {
                                let turn_id = s.last_turn.clone();
                                let text = turn_id
                                    .as_ref()
                                    .and_then(|id| s.final_text_for_turn(id))
                                    .or_else(|| s.final_text());
                                WaitResult {
                                    outcome: s.last_outcome.clone(),
                                    text,
                                    turn_id,
                                }
                            })
                        })
                        .await
                }
                Some(prompt_id) => {
                    session
                        .hub
                        .wait_for(|s| {
                            if s.queue.iter().any(|prompt| prompt.id == prompt_id) {
                                return s.persistence_error.as_deref().and_then(persistence_failure);
                            }
                            let Some(message) = s
                                .messages
                                .iter()
                                .rev()
                                .find(|m| m.prompt_id.as_ref() == Some(&prompt_id))
                            else {
                                return Some(WaitResult {
                                    outcome: Some(TurnOutcome::Cancelled),
                                    text: None,
                                    turn_id: None,
                                });
                            };
                            let Some(turn_id) = message.turn_id.clone() else {
                                return Some(WaitResult {
                                    outcome: Some(TurnOutcome::Failed {
                                        error: "the prompt is not associated with a turn".into(),
                                    }),
                                    text: None,
                                    turn_id: None,
                                });
                            };
                            if let Some(outcome) = s.turn_outcomes.get(&turn_id) {
                                return Some(WaitResult {
                                    outcome: Some(outcome.clone()),
                                    text: s.final_text_for_turn(&turn_id),
                                    turn_id: Some(turn_id.clone()),
                                });
                            }
                            if let Some(error) = &s.persistence_error {
                                return persistence_failure(error);
                            }
                            None
                        })
                        .await
                }
            };
            done(result)
        }
        methods::SHUTDOWN => {
            tokio::spawn(async move {
                // Lets the reply reach the client.
                tokio::time::sleep(Duration::from_millis(20)).await;
                session.shutdown.cancel();
            });
            done(Value::Null)
        }
        methods::APPROVAL_LIST => done(session.hub.read(|s| s.approvals.clone())),
        methods::APPROVAL_RESPOND => done(session.respond(parse_params(params)?)?),
        methods::ELICITATION_LIST => done(session.hub.read(|s| s.elicitations.clone())),
        methods::ELICITATION_RESPOND => done(session.respond_elicitation(parse_params(params)?)?),
        methods::COMMAND_LIST => {
            session.activate_startup().await;
            done(session.commands())
        }
        methods::COMMAND_RUN => {
            let CommandParams { name, args } = parse_params(params)?;
            session.activate_startup().await;
            let _ = session
                .run_hooks(
                    "command.before",
                    json!({"name": name, "args": args}),
                    &session.shutdown,
                )
                .await;
            match session.run_command(&name, &args, &session.shutdown).await? {
                CommandResult::Output(output) => done(json!({"output": output})),
                CommandResult::Prompt(prompt) => done(json!({"prompt": prompt})),
            }
        }
        methods::TOOL_LIST => {
            session.activate_for_turn().await;
            done(session.tool_definitions())
        }
        methods::EXEC_LIST => done(session.list_execs()),
        methods::EXEC_WAIT => {
            let result = session
                .wait_exec(parse_params(params)?)
                .await
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        methods::EXEC_READ => {
            let result = session
                .read_exec(parse_params(params)?)
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        methods::EXEC_STOP => {
            let params: rholet_protocol::method::ExecParams = parse_params(params)?;
            let result = session
                .stop_exec(&params.exec_id)
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        methods::MODEL_LIST => done(session.models().await),
        methods::PLUGIN_LIST => done(session.hub.read(|s| s.plugins.clone())),
        methods::PLUGIN_ENABLE | methods::PLUGIN_RELOAD | methods::PLUGIN_DISABLE => {
            let PluginParams { name } = parse_params(params)?;
            done(
                session
                    .restart_plugin(&name, method != methods::PLUGIN_DISABLE)
                    .await?,
            )
        }
        methods::PLUGIN_CALL => {
            let PluginCallParams {
                plugin,
                method,
                params,
            } = parse_params(params)?;
            session.activate(|spec| spec.manifest.name == plugin).await;
            let entry = session.registry.lock().unwrap().rpc(&plugin, &method);
            let missing = || ErrorObject::not_found(format!("plugin {plugin} does not expose {method}"));
            let result = session
                .invoke(&entry.ok_or_else(missing)?, "run", params, &session.shutdown)
                .await;
            result.map_err(|e| ErrorObject::internal(e.message))
        }
        _ => Err(ErrorObject::method_not_found(&method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rholet_protocol::{Block, EventEnvelope, PromptId, QueuedPrompt};

    #[tokio::test]
    async fn a_turn_can_be_cancelled_from_the_moment_it_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let paths = Paths {
            config_dir: at("config"),
            data_dir: at("data"),
            state_dir: at("state"),
            runtime_dir: at("run"),
        };
        let id = SessionId::from("s");
        fs::create_dir_all(paths.session_dir(&id)).unwrap();
        let meta = json!({"id": "s", "cwd": dir.path(), "created_at": 1});
        let created = EventEnvelope {
            seq: 1,
            at: 1,
            event: Event::SessionCreated {
                meta: serde_json::from_value(meta).unwrap(),
            },
        };
        Journal::open(&paths.journal_file(&id))
            .unwrap()
            .0
            .append(&created)
            .unwrap();
        let (session, _listener, _, _lock) = open(paths, &id, at("rh")).unwrap();
        let turns = tokio::spawn(session.clone().run_turns(None));

        for round in 0..50 {
            session
                .hub
                .wait_for(|state| state.turn.is_none().then_some(()))
                .await;
            while session.turn.lock().unwrap().is_some() {
                tokio::task::yield_now().await;
            }
            let prompt = QueuedPrompt {
                id: PromptId::generate(),
                blocks: vec![Block::Text { text: "hi".into() }],
            };
            session.hub.commit(Event::PromptQueued { prompt }).unwrap();
            let waiting = session.clone();
            let cancelled = std::thread::spawn(move || {
                while waiting
                    .hub
                    .read(|state| state.turn.is_none() && state.turn_outcomes.len() == round)
                {
                    std::hint::spin_loop();
                }
                waiting.cancel(false).unwrap() || waiting.hub.read(|state| state.turn.is_none())
            });
            session.work.notify_one();
            let cancelled = tokio::task::spawn_blocking(|| cancelled.join().unwrap())
                .await
                .unwrap();
            assert!(cancelled, "round {round}");
        }
        turns.abort();
    }
}
