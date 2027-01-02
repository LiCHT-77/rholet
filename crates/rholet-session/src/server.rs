use crate::hub;
use crate::listeners;
use crate::requests;
use crate::session;
use crate::settings;
use crate::telemetry;
use anyhow::{Context, Result, bail};
use rholet_client::{LocalBroker, broker::StartReport};
use rholet_plugin::Activate;
use rholet_protocol::{
    Block, Decision, ElicitationAction, Event, SessionId, ToolStatus, TurnId, TurnOutcome,
};
use rholet_store::{Index, Journal, Paths, SessionLock, journal::fold, paths::create_runtime_dir};
use rustix::process;
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    net::UnixListener,
    signal::unix::{SignalKind, signal},
    task::{self, JoinSet},
    time::{self, timeout},
};
use tokio_util::sync::CancellationToken;

const INDEX_INTERVAL: Duration = Duration::from_millis(200);
const FAREWELL_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run(paths: Paths, id: SessionId, exe: PathBuf) -> Result<()> {
    let report = |report: &StartReport| {
        let mut stdout = io::stdout();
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

type Opened = (Arc<session::Session>, UnixListener, Option<TurnId>, SessionLock);

fn open(paths: Paths, id: &SessionId, exe: PathBuf) -> Result<Opened> {
    // Fails only for a process that already leads its group, and then there is nothing to leave.
    let _ = process::setsid();
    let Some(mut lock) = SessionLock::acquire(&paths.lock_file(id))? else {
        bail!("the session is already running")
    };
    let (journal, events) = Journal::open(&paths.journal_file(id))?;
    let state = fold(&events).context("the journal does not start with session.created")?;
    let (config, _) = settings::load_config(&paths, state.meta.cwd.as_ref())?;
    let last = events.last().expect("a folded journal has events");

    let hub = hub::Hub::new(state, journal, last);
    let broker = LocalBroker::new(paths.clone(), exe);
    let telemetry = telemetry::Telemetry::open(&paths.telemetry_file(id));
    let session = Arc::new_cyclic(|session: &Weak<session::Session>| {
        session::Session::new(hub, config, paths, broker, telemetry, session.clone())
    });
    session.plugins.refresh_catalog()?;
    settings::apply_config_defaults(&session.hub, &session.plugins.config())
        .map_err(|e| anyhow::anyhow!(e))?;
    let resumed = recover(&session);
    session.execs.recover();

    create_runtime_dir(&session.paths.runtime_dir)?;
    let socket = session.paths.socket_file(id);
    let _ = fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("cannot listen on {}", socket.display()))?;
    lock.publish(&socket)?;
    Ok((session, listener, resumed, lock))
}

const NEVER_RAN: &str = "the session process stopped before this ran";

fn recover(session: &session::Session) -> Option<TurnId> {
    let state = session.hub.snapshot().state;
    let resumable: Vec<_> = session
        .tools
        .open_calls()
        .into_iter()
        .map(|call| call.id)
        .collect();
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
            action: ElicitationAction::Cancel,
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
        let _ = session
            .tools
            .finish(&run.call_id, ToolStatus::Interrupted, vec![text_block(reason)]);
    }
    let turn_id = state.turn?;
    if waiting {
        return Some(turn_id);
    }
    session.tools.settle_calls(ToolStatus::Interrupted, NEVER_RAN);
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

fn text_block(text: &str) -> Block {
    Block::Text { text: text.into() }
}

async fn serve(
    session: Arc<session::Session>,
    listener: UnixListener,
    resumed: Option<TurnId>,
    lock: SessionLock,
) {
    let shutdown = session.shutdown.clone();
    let turns = tokio::spawn(session.turns.clone().run(resumed));
    let index = tokio::spawn(keep_index(session.clone()));
    listeners::Listeners {
        hub: session.hub.clone(),
        plugins: session.plugins.clone(),
        shutdown: shutdown.clone(),
    }
    .start();
    if session
        .plugins
        .available()
        .iter()
        .any(|spec| spec.manifest.activate == Activate::Startup)
    {
        let plugins = session.plugins.clone();
        tokio::spawn(async move { plugins.activate_startup().await });
    }
    tokio::spawn({
        // Left behind when the previous process crashed.
        let connections = session.connections.clone();
        async move { connections.stop_children().await }
    });
    let mut terminate = signal(SignalKind::terminate()).expect("signals can be handled");
    let mut interrupt = signal(SignalKind::interrupt()).expect("signals can be handled");
    let mut connections = JoinSet::new();
    let farewell = CancellationToken::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(requests::connection(session.clone(), stream, farewell.clone()));
                }
                Err(e) => {
                    tracing::error!("cannot accept a connection: {e}");
                    time::sleep(Duration::from_millis(100)).await;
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
    session.mcp.close_all().await;
    session.plugins.unload_all().await;
    session.connections.stop_children().await;
    session.execs.stop_all().await;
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
    drop(lock);
    let _ = timeout(FAREWELL_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}

async fn write_index(session: Arc<session::Session>) -> Result<()> {
    task::spawn_blocking(move || Index::open(&session.paths)?.upsert(&session.hub.summary())).await?
}

async fn keep_index(session: Arc<session::Session>) {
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
            _ = time::sleep(INDEX_INTERVAL) => {}
            () = session.shutdown.cancelled() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::open;
    use rholet_protocol::{Block, Event, EventEnvelope, PromptId, QueuedPrompt, SessionId};
    use rholet_store::{Journal, Paths};
    use serde_json::json;
    use std::{fs, hint, thread};
    use tokio::task;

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
        let turns = tokio::spawn(session.turns.clone().run(None));

        for round in 0..50 {
            session
                .hub
                .wait_for(|state| state.turn.is_none().then_some(()))
                .await;
            while session.turns.current().is_some() {
                task::yield_now().await;
            }
            let prompt = QueuedPrompt {
                id: PromptId::generate(),
                blocks: vec![Block::Text { text: "hi".into() }],
            };
            session.hub.commit(Event::PromptQueued { prompt }).unwrap();
            let waiting = session.clone();
            let cancelled = thread::spawn(move || {
                while waiting
                    .hub
                    .read(|state| state.turn.is_none() && state.turn_outcomes.len() == round)
                {
                    hint::spin_loop();
                }
                waiting.prompts.cancel(false).unwrap() || waiting.hub.read(|state| state.turn.is_none())
            });
            session.turns.wake();
            let cancelled = task::spawn_blocking(|| cancelled.join().unwrap()).await.unwrap();
            assert!(cancelled, "round {round}");
        }
        turns.abort();
    }
}
