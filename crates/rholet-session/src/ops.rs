use crate::{
    exec::ExecStart,
    session::{Connection, Session},
    telemetry::attrs,
};
use futures_util::future::BoxFuture;
use rholet_auth::ProviderAuth;
use rholet_client::{RpcClient, check_compatible_session};
use rholet_plugin::{
    HostOps, PluginError,
    host::OpResult,
    registry::{Kind, Offer},
};
use rholet_protocol::{
    Approval, ApprovalId, Block, CallId, DeltaKind, Elicitation, ElicitationId, ElicitationMode, ErrorObject,
    Event, MAX_LIVE_OUTPUT, NoticeLevel, TurnId, Usage, keep_tail,
    method::{CreateParams, UpdateParams, notification},
    normalize_url, now_ms, validate_message, validate_schema,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const OUTPUT_INTERVAL: Duration = Duration::from_millis(40);

fn parse<T: DeserializeOwned>(args: Value) -> OpResult<T> {
    Ok(serde_json::from_value(args)?)
}

fn text(args: &Value, key: &str) -> OpResult<String> {
    let value = args[key]
        .as_str()
        .ok_or_else(|| PluginError::new(format!("{key} must be a string")))?;
    Ok(value.to_owned())
}

fn failed(e: impl Into<anyhow::Error>) -> PluginError {
    PluginError::new(format!("{:#}", e.into()))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StreamEvent {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ThinkingData {
        provider_data: Value,
    },
    ToolCall {
        id: CallId,
        name: String,
        input: Value,
    },
    Response {
        id: String,
    },
    Usage {
        #[serde(flatten)]
        usage: Usage,
    },
    Stop {
        reason: String,
    },
}

impl HostOps for Session {
    fn call(self: Arc<Self>, plugin: String, op: String, args: Value) -> BoxFuture<'static, OpResult> {
        Box::pin(async move {
            match op.as_str() {
                "turn.context" | "turn.take_queued" | "turn.generate" | "turn.run_tool" => {
                    let turn_id = TurnId(text(&args, "turn_id")?);
                    let turn = self.turn.lock().unwrap().clone().filter(|t| t.id == turn_id);
                    let cancel = turn.ok_or_else(PluginError::aborted)?.cancel;
                    if cancel.is_cancelled() {
                        return Err(PluginError::aborted());
                    }
                    match op.as_str() {
                        "turn.context" => self.build_context(&cancel, Some(&turn_id)).await,
                        "turn.take_queued" => {
                            Ok(self.take_queued(&turn_id).map_err(PluginError::new)?.into())
                        }
                        "turn.generate" => {
                            let request = parse(args["request"].clone())?;
                            Ok(json!(self.generate(request, true, Some(turn_id), &cancel).await?))
                        }
                        _ => Ok(json!(self.run_tool(parse(args["call"].clone())?, &cancel).await?)),
                    }
                }
                "exec.start" => Ok(json!(self.start_exec(parse::<ExecStart>(args)?)?)),
                "exec.wait" => Ok(json!(self.wait_exec(parse(args)?).await?)),
                "exec.read" => Ok(json!(self.read_exec(parse(args)?)?)),
                "exec.stop" => {
                    let id = rholet_protocol::ExecId(text(&args, "exec_id")?);
                    Ok(json!(self.stop_exec(&id)?))
                }
                "exec.list" => Ok(self.list_execs()),
                "model.complete" => {
                    let mut args = args;
                    let turn_id = args
                        .get("turn_id")
                        .and_then(Value::as_str)
                        .map(|id| TurnId(id.into()));
                    if let Some(object) = args.as_object_mut() {
                        object.remove("turn_id");
                    }
                    let (cancel, _cancel_on_drop) = if let Some(turn_id) = &turn_id {
                        let turn = self
                            .turn
                            .lock()
                            .unwrap()
                            .clone()
                            .filter(|turn| &turn.id == turn_id);
                        (turn.ok_or_else(PluginError::aborted)?.cancel, None)
                    } else {
                        let cancel = CancellationToken::new();
                        (cancel.clone(), Some(cancel.drop_guard()))
                    };
                    Ok(json!(self.generate(parse(args)?, false, turn_id, &cancel).await?))
                }
                "model.list" => Ok(json!(self.models().await)),
                "approvals.request" => {
                    let approval = Approval {
                        id: ApprovalId::generate(),
                        call_id: None,
                        title: text(&args, "title")?,
                        detail: args["detail"].as_str().unwrap_or_default().into(),
                        reason: args["reason"].as_str().unwrap_or_default().into(),
                        created_at: now_ms(),
                    };
                    let answer = self
                        .request_approval(approval, &self.shutdown)
                        .await
                        .map_err(PluginError::new)?;
                    Ok(json!(answer.ok_or_else(PluginError::aborted)?.decision))
                }
                "elicitations.request" => {
                    let message = text(&args, "message")?;
                    let mode = match (args.get("requested_schema"), args["url"].as_str()) {
                        (Some(schema), None) => {
                            validate_schema(schema).map_err(PluginError::new)?;
                            validate_message(&message).map_err(PluginError::new)?;
                            ElicitationMode::Form {
                                requested_schema: schema.clone(),
                            }
                        }
                        (None, Some(url)) => ElicitationMode::Url {
                            url: normalize_url(url).map_err(PluginError::new)?,
                        },
                        _ => return Err(PluginError::new("either requested_schema or url is required")),
                    };
                    let elicitation = Elicitation {
                        id: ElicitationId::generate(),
                        call_id: args["call_id"].as_str().map(|id| CallId(id.into())),
                        message,
                        mode,
                        created_at: now_ms(),
                    };
                    let answer = self
                        .request_elicitation(elicitation, &self.shutdown)
                        .await
                        .map_err(PluginError::new)?;
                    Ok(json!(answer.ok_or_else(PluginError::aborted)?))
                }
                "accounts.get" => {
                    let name = text(&args, "name")?;
                    let entry = self.provider(&name).await?;
                    let auth: Option<ProviderAuth> = parse(entry.offer.spec["auth"].clone())?;
                    let auth = auth.ok_or_else(|| {
                        PluginError::new(format!("the provider {name} has no account sign-in"))
                    })?;
                    let connection = auth.connect(&self.paths, &name).map_err(PluginError::new)?;
                    let access = connection.access().await;
                    Ok(json!(access.map_err(|e| PluginError {
                        retryable: e.is_retryable(),
                        ..PluginError::new(e)
                    })?))
                }
                "sessions.list" => Ok(json!(self.broker.list().await.map_err(failed)?)),
                "sessions.create" => {
                    let params: CreateParams = parse(args)?;
                    let cwd = params
                        .cwd
                        .unwrap_or_else(|| self.hub.read(|s| s.meta.cwd.clone()));
                    let params = CreateParams {
                        cwd: Some(cwd),
                        ..params
                    };
                    let id = self.broker.create(params).await.map_err(failed)?;
                    Ok(json!({"session_id": id}))
                }
                "sessions.stop" | "sessions.delete" | "sessions.connect" => {
                    let id = text(&args, "session_id")?.as_str().into();
                    if op == "sessions.stop" {
                        return Ok(json!(self.broker.stop(&id).await.map_err(failed)?));
                    }
                    if op == "sessions.delete" {
                        return Ok(json!(self.broker.delete(&id).await.map_err(failed)?));
                    }
                    let (rpc, notifications) =
                        RpcClient::new(self.broker.connect(&id).await.map_err(failed)?);
                    check_compatible_session(&rpc, &id)
                        .await
                        .map_err(|e| PluginError::new(e.message))?;
                    let connection = Connection {
                        plugin,
                        rpc,
                        notifications: Arc::new(tokio::sync::Mutex::new(notifications)),
                    };
                    // Never used twice, so that a closed connection cannot reach the one that came after.
                    static NEXT: AtomicU32 = AtomicU32::new(1);
                    let rid = NEXT.fetch_add(1, Ordering::Relaxed);
                    self.connections.lock().unwrap().insert(rid, connection);
                    Ok(rid.into())
                }
                "sessions.call" => {
                    let method = text(&args, "method")?;
                    let rpc = self.connection(&plugin, &args, |c| c.rpc.clone())?;
                    let result = rpc.call(&method, args["params"].clone()).await;
                    result.map_err(|e: ErrorObject| PluginError::new(e.message))
                }
                "codemode.run" => crate::codemode::run(self.clone(), plugin.clone(), args).await,
                "sessions.next_event" => {
                    let notifications = self.connection(&plugin, &args, |c| c.notifications.clone())?;
                    let next = notifications.lock().await.recv().await;
                    Ok(next.map_or(Value::Null, |n| match n.method.as_str() {
                        notification::EVENT => n.params,
                        other => json!({"type": other}),
                    }))
                }
                _ => match op.strip_prefix("mcp.") {
                    Some(op) => self.call_mcp(plugin, op, args).await,
                    None => Err(PluginError::new(format!("unknown operation: {op}"))),
                },
            }
        })
    }

    fn call_sync(&self, plugin: &str, op: &str, args: Value) -> OpResult {
        match op {
            "log" => {
                let text = text(&args, "text")?;
                match args["level"].as_str() {
                    Some("error") => tracing::error!(plugin, "{text}"),
                    Some("warn") => tracing::warn!(plugin, "{text}"),
                    Some("debug") => tracing::debug!(plugin, "{text}"),
                    _ => tracing::info!(plugin, "{text}"),
                }
            }
            "notify" => {
                let level: NoticeLevel = parse(args["level"].clone())?;
                self.notify(plugin, level, text(&args, "text")?);
            }
            "env" => return Ok(std::env::var(text(&args, "name")?).ok().into()),
            "register" => {
                let offer: Offer = parse(args)?;
                let source = self.specs.lock().unwrap().get(plugin).map(|s| s.source);
                let source = source.ok_or_else(|| PluginError::new("the plugin was removed"))?;
                if offer.kind == Kind::Event {
                    self.listening.notify_one();
                }
                let kind = offer.kind;
                let id = self.registry.lock().unwrap().add(plugin, source, offer);
                if kind == Kind::Command {
                    let _ = self.hub.commit(Event::CommandsChanged);
                }
                return Ok(id.into());
            }
            "unregister" => {
                let removed = self
                    .registry
                    .lock()
                    .unwrap()
                    .remove(plugin, args["id"].as_u64().unwrap_or_default() as u32);
                if let Some(entry) = removed {
                    self.close_event_lane(&entry);
                    if entry.offer.kind == Kind::Command {
                        let _ = self.hub.commit(Event::CommandsChanged);
                    }
                }
            }
            "messages" => return Ok(json!(self.hub.read(|s| s.model_messages()))),
            "turn.open_calls" => {
                let turn_id = TurnId(text(&args, "turn_id")?);
                if self.turn.lock().unwrap().as_ref().is_none_or(|t| t.id != turn_id) {
                    return Err(PluginError::aborted());
                }
                return Ok(json!(self.open_calls()));
            }
            "session.meta" => return Ok(json!(self.hub.read(|s| s.meta.clone()))),
            "session.update" => {
                let params: UpdateParams = parse(args)?;
                self.update(params).map_err(|e| PluginError::new(e.message))?;
            }
            "state.get" => {
                let key = text(&args, "key")?;
                return Ok(self
                    .hub
                    .read(|s| s.plugin_state.get(plugin).and_then(|p| p.get(&key)).cloned())
                    .into());
            }
            "state.set" => {
                let (key, value) = (text(&args, "key")?, args["value"].clone());
                self.hub
                    .commit_if(|s| {
                        let current = s
                            .plugin_state
                            .get(plugin)
                            .and_then(|p| p.get(&key))
                            .unwrap_or(&Value::Null);
                        (current != &value).then(|| Event::PluginStateChanged {
                            plugin: plugin.into(),
                            key,
                            value,
                        })
                    })
                    .map_err(PluginError::new)?;
            }
            "schema.validate" => {
                let result =
                    crate::schema::validate_as(&text(&args, "what")?, &args["schema"], &args["value"]);
                return Ok(json!(result.err()));
            }
            "mcp.verify_skill_file" => {
                let result = rholet_mcp::verify_skill_file(&args["skill"], &args["contents"]);
                return Ok(json!(result.err()));
            }
            "tools.list" => return Ok(self.tool_definitions()),
            "commands.list" => return Ok(json!(self.commands())),
            "events.emit" => {
                let (name, payload) = (text(&args, "name")?, args["payload"].clone());
                let _ = self.hub.commit(Event::Custom {
                    plugin: plugin.into(),
                    name,
                    payload,
                });
            }
            "tool.output" => self.buffer_output(CallId(text(&args, "call_id")?), &text(&args, "text")?),
            "stream.event" => {
                let stream = args["stream_id"].as_u64().unwrap_or_default() as u32;
                self.stream_event(stream, parse(args["event"].clone())?)?;
            }
            "sessions.close" => {
                let rid = args["rid"].as_u64().unwrap_or_default() as u32;
                let mut open = self.connections.lock().unwrap();
                if open.get(&rid).is_some_and(|c| c.plugin == plugin) {
                    open.remove(&rid);
                }
            }
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(Value::Null)
    }
}

impl Session {
    fn connection<T>(&self, plugin: &str, args: &Value, pick: impl Fn(&Connection) -> T) -> OpResult<T> {
        let rid = args["rid"].as_u64().unwrap_or_default() as u32;
        let open = self.connections.lock().unwrap();
        let connection = open.get(&rid).filter(|c| c.plugin == plugin);
        connection
            .map(pick)
            .ok_or_else(|| PluginError::new("the connection is closed"))
    }

    fn stream_event(&self, id: u32, event: StreamEvent) -> OpResult<()> {
        let mut streams = self.streams.lock().unwrap();
        let stream = streams.get_mut(&id).ok_or_else(PluginError::aborted)?;
        if stream.telemetry.first_chunk_ms.is_none() {
            let elapsed = stream.telemetry.span.elapsed_ms();
            stream.telemetry.first_chunk_ms = Some(elapsed);
            stream
                .telemetry
                .span
                .add_event("rholet.ai.first_chunk", attrs(json!({})));
        }
        if let StreamEvent::Response { id } = event {
            stream.telemetry.response_id = Some(id);
            return Ok(());
        }
        let message = &mut stream.message;
        let message_id = message.id.clone();
        let live = match event {
            StreamEvent::Text { text } => {
                message.push_delta(DeltaKind::Text, &text);
                Event::MessageDelta {
                    message_id,
                    kind: DeltaKind::Text,
                    text,
                }
            }
            StreamEvent::Thinking { text } => {
                message.push_delta(DeltaKind::Thinking, &text);
                Event::MessageDelta {
                    message_id,
                    kind: DeltaKind::Thinking,
                    text,
                }
            }
            StreamEvent::ThinkingData { provider_data: data } => {
                if let Some(Block::Thinking {
                    provider_data: open @ None,
                    ..
                }) = message.blocks.last_mut()
                {
                    *open = Some(data);
                    return Ok(());
                }
                let block = Block::Thinking {
                    text: String::new(),
                    provider_data: Some(data),
                };
                message.blocks.push(block.clone());
                Event::MessageBlock { message_id, block }
            }
            StreamEvent::ToolCall { id, name, input } => {
                let taken = |id: &CallId| {
                    id.as_str().is_empty()
                        || message
                            .blocks
                            .iter()
                            .any(|b| matches!(b, Block::ToolCall { id: other, .. } if other == id))
                        || self.hub.read(|s| s.tool(id).is_some())
                };
                let id = if taken(&id) { CallId::generate() } else { id };
                let block = Block::ToolCall { id, name, input };
                message.blocks.push(block.clone());
                Event::MessageBlock { message_id, block }
            }
            StreamEvent::Response { .. } => return Ok(()),
            StreamEvent::Usage { usage } => {
                *message.usage.get_or_insert_default() += usage;
                return Ok(());
            }
            StreamEvent::Stop { reason } => {
                message.stop_reason = Some(reason);
                return Ok(());
            }
        };
        if stream.live {
            self.hub.commit(live).map_err(PluginError::new)?;
        }
        Ok(())
    }

    fn buffer_output(&self, call_id: CallId, text: &str) {
        let mut outputs = self.outputs.lock().unwrap();
        let fresh = !outputs.contains_key(&call_id);
        let buffer = outputs.entry(call_id.clone()).or_default();
        buffer.push_str(text);
        keep_tail(buffer, MAX_LIVE_OUTPUT);
        if fresh {
            let _ = self.flushes.send(call_id);
        }
    }

    pub async fn publish_outputs(self: Arc<Self>, mut due: tokio::sync::mpsc::UnboundedReceiver<CallId>) {
        while let Some(call_id) = due.recv().await {
            let session = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(OUTPUT_INTERVAL).await;
                let text = session.outputs.lock().unwrap().remove(&call_id);
                let _ = session.hub.commit_if(|s| {
                    let running = s.tool(&call_id).is_some_and(|run| !run.status.is_finished());
                    let text = text.filter(|text| running && !text.is_empty())?;
                    Some(Event::ToolOutput { call_id, text })
                });
            });
        }
    }
}
