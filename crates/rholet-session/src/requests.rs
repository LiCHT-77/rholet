use crate::hub;
use crate::plugins;
use crate::session;
use crate::settings;
use rholet_client::{Wire, rpc::answer};
use rholet_protocol::{
    ErrorObject, Message, RpcResult, SessionStatus, TurnOutcome,
    method::{
        CancelParams, CommandParams, DiscoverResult, EventsParams, ExecParams, HistoryParams,
        PluginCallParams, PluginParams, WaitParams, WaitResult, session as methods,
    },
    rpc::parse_params,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{future::pending, sync::Arc, time::Duration};
use tokio::{
    net::UnixStream,
    sync::{Semaphore, mpsc},
    time,
};
use tokio_util::sync::CancellationToken;

const MAX_IN_FLIGHT: u32 = 64;

pub async fn connection(session: Arc<session::Session>, stream: UnixStream, farewell: CancellationToken) {
    let (read, write) = stream.into_split();
    let (Wire { tx, rx }, written) = Wire::with_writer(read, write);
    let event_queue_bytes = session.plugins.config().limits.event_queue_bytes;
    let outbox = Arc::new(hub::Outbox::new(event_queue_bytes));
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

async fn answer_requests(
    session: Arc<session::Session>,
    mut requests: mpsc::Receiver<String>,
    outbox: &Arc<hub::Outbox>,
) {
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

async fn handle(
    session: Arc<session::Session>,
    outbox: Arc<hub::Outbox>,
    method: String,
    params: Value,
) -> RpcResult {
    let (session, method) = (&session, method.as_str());
    match method.split_once('.').map_or("", |(topic, _)| topic) {
        "session" => handle_session(session, &outbox, method, params).await,
        "approval" | "elicitation" => handle_question(session, method, params),
        "command" => handle_command(session, method, params).await,
        "exec" => handle_exec(session, method, params).await,
        "plugin" => handle_plugin(session, method, params).await,
        _ => match method {
            methods::DISCOVER => done(DiscoverResult::new(methods::ALL)),
            methods::CONFIG_RELOAD => done(session.plugins.reload(|| session.is_busy()).await?),
            methods::TOOL_LIST => {
                session.plugins.activate_for_turn().await;
                done(session.tools.definitions())
            }
            methods::MODEL_LIST => done(session.plugins.models().await),
            _ => Err(ErrorObject::method_not_found(method)),
        },
    }
}

async fn handle_session(
    session: &Arc<session::Session>,
    outbox: &hub::Outbox,
    method: &str,
    params: Value,
) -> RpcResult {
    match method {
        methods::GET => done(session.hub.snapshot()),
        methods::HISTORY => {
            let params: HistoryParams = parse_params(params)?;
            let page = session.hub.history(params.before.as_ref(), params.limit);
            done(page.ok_or_else(|| {
                ErrorObject::invalid_params("before does not name a message in this session")
            })?)
        }
        methods::EVENTS => {
            let params: EventsParams = parse_params(params)?;
            let page = session.hub.events_after(params.after, params.limit);
            done(page.map_err(ErrorObject::internal)?)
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
        methods::PROMPT => done(session.prompts.submit(parse_params(params)?).await?),
        methods::CANCEL => {
            let params: CancelParams = parse_params(params)?;
            done(
                json!({"cancelled": session.prompts.cancel(params.clear_queue).map_err(ErrorObject::internal)?}),
            )
        }
        methods::UPDATE => done(settings::update(&session.hub, parse_params(params)?)?),
        methods::WAIT => done(wait(session, parse_params(params)?).await),
        methods::SHUTDOWN => {
            let session = session.clone();
            tokio::spawn(async move {
                // Lets the reply reach the client.
                time::sleep(Duration::from_millis(20)).await;
                session.shutdown.cancel();
            });
            done(Value::Null)
        }
        _ => Err(ErrorObject::method_not_found(method)),
    }
}

async fn wait(session: &session::Session, params: WaitParams) -> WaitResult {
    let persistence_failure = |error: &str| {
        Some(WaitResult {
            outcome: Some(TurnOutcome::Failed {
                error: format!("the session journal is unusable: {error}"),
            }),
            text: None,
            turn_id: None,
        })
    };
    match params.prompt_id {
        None => {
            session
                .hub
                .wait_for(|s| {
                    if let Some(error) = &s.persistence_error {
                        return persistence_failure(error);
                    }
                    (s.status() == SessionStatus::Idle).then(|| {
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
    }
}

fn handle_question(session: &session::Session, method: &str, params: Value) -> RpcResult {
    match method {
        methods::APPROVAL_LIST => done(session.hub.read(|s| s.approvals.clone())),
        methods::APPROVAL_RESPOND => done(session.approvals.respond(parse_params(params)?)?),
        methods::ELICITATION_LIST => done(session.hub.read(|s| s.elicitations.clone())),
        methods::ELICITATION_RESPOND => done(session.elicitations.respond(parse_params(params)?)?),
        _ => Err(ErrorObject::method_not_found(method)),
    }
}

async fn handle_command(session: &Arc<session::Session>, method: &str, params: Value) -> RpcResult {
    match method {
        methods::COMMAND_LIST => {
            session.plugins.activate_startup().await;
            done(session.plugins.commands())
        }
        methods::COMMAND_RUN => {
            let CommandParams { name, args } = parse_params(params)?;
            session.plugins.activate_startup().await;
            let _ = session
                .plugins
                .run_hooks(
                    "command.before",
                    json!({"name": name, "args": args}),
                    &session.shutdown,
                )
                .await;
            match session
                .plugins
                .run_command(&name, &args, &session.shutdown)
                .await?
            {
                plugins::CommandResult::Output(output) => done(json!({"output": output})),
                plugins::CommandResult::Prompt(prompt) => done(json!({"prompt": prompt})),
            }
        }
        _ => Err(ErrorObject::method_not_found(method)),
    }
}

async fn handle_exec(session: &Arc<session::Session>, method: &str, params: Value) -> RpcResult {
    match method {
        methods::EXEC_LIST => done(session.execs.list()),
        methods::EXEC_WAIT => {
            let result = session
                .execs
                .wait(parse_params(params)?)
                .await
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        methods::EXEC_READ => {
            let result = session
                .execs
                .read(parse_params(params)?)
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        methods::EXEC_STOP => {
            let params: ExecParams = parse_params(params)?;
            let result = session
                .execs
                .stop(&params.exec_id)
                .map_err(|e| ErrorObject::internal(e.message))?;
            done(result)
        }
        _ => Err(ErrorObject::method_not_found(method)),
    }
}

async fn handle_plugin(session: &Arc<session::Session>, method: &str, params: Value) -> RpcResult {
    match method {
        methods::PLUGIN_LIST => done(session.hub.read(|s| s.plugins.clone())),
        methods::PLUGIN_ENABLE | methods::PLUGIN_RELOAD | methods::PLUGIN_DISABLE => {
            let PluginParams { name } = parse_params(params)?;
            done(
                session
                    .plugins
                    .restart(&name, method != methods::PLUGIN_DISABLE)
                    .await?,
            )
        }
        methods::PLUGIN_CALL => {
            let PluginCallParams {
                plugin,
                method,
                params,
            } = parse_params(params)?;
            session
                .plugins
                .activate(|spec| spec.manifest.name == plugin)
                .await;
            let entry = session.plugins.rpc(&plugin, &method);
            let missing = || ErrorObject::not_found(format!("plugin {plugin} does not expose {method}"));
            let result = session
                .plugins
                .invoke(&entry.ok_or_else(missing)?, "run", params, &session.shutdown)
                .await;
            result.map_err(|e| ErrorObject::internal(e.message))
        }
        _ => Err(ErrorObject::method_not_found(method)),
    }
}
