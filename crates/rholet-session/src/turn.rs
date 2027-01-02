use crate::args;
use crate::hub;
use crate::plugins;
use crate::streams;
use crate::telemetry;
use crate::tools;
use rholet_plugin::{OpResult, PluginError, registry::Kind};
use rholet_protocol::{Block, ChatMessage, Event, MessageId, Role, ToolStatus, TurnId, TurnOutcome, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    future,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
pub struct GenerateRequest {
    model: Option<String>,
    #[serde(default)]
    system: String,
    #[serde(default)]
    messages: Value,
    #[serde(default)]
    tools: Vec<Value>,
    max_tokens: Option<u64>,
    effort: Option<String>,
}

struct BuiltContext {
    value: Value,
    reused_messages_json: Option<String>,
}

#[derive(Clone)]
pub struct ActiveTurn {
    pub id: TurnId,
    pub cancel: CancellationToken,
}

pub struct Turns {
    hub: Arc<hub::Hub>,
    plugins: Arc<plugins::Plugins>,
    tools: Arc<tools::Tools>,
    telemetry: telemetry::Telemetry,
    shutdown: CancellationToken,
    pub streams: streams::Streams,
    active: Mutex<Option<ActiveTurn>>,
    context_cover: Mutex<Option<(u32, MessageId)>>,
    work: Notify,
}

impl Turns {
    pub fn new(
        hub: Arc<hub::Hub>,
        plugins: Arc<plugins::Plugins>,
        tools: Arc<tools::Tools>,
        telemetry: telemetry::Telemetry,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            streams: streams::Streams::new(hub.clone()),
            hub,
            plugins,
            tools,
            telemetry,
            shutdown,
            active: Default::default(),
            context_cover: Default::default(),
            work: Notify::new(),
        }
    }

    pub fn current(&self) -> Option<ActiveTurn> {
        self.active.lock().unwrap().clone()
    }

    pub fn wake(&self) {
        self.work.notify_one();
    }

    pub async fn call(&self, op: &str, args: Value) -> OpResult {
        match op {
            "context" => {
                let turn = self.running_turn(&args)?;
                self.build_context(&turn.cancel, Some(&turn.id)).await
            }
            "take_queued" => {
                let turn = self.running_turn(&args)?;
                Ok(self.take_queued(&turn.id).map_err(PluginError::new)?.into())
            }
            "generate" => {
                let turn = self.running_turn(&args)?;
                let request = args::parse(args["request"].clone())?;
                Ok(json!(
                    self.generate(request, true, Some(turn.id), &turn.cancel).await?
                ))
            }
            "run_tool" => {
                let turn = self.running_turn(&args)?;
                Ok(json!(
                    self.tools
                        .run(args::parse(args["call"].clone())?, Some(&turn.id), &turn.cancel)
                        .await?
                ))
            }
            _ => Err(PluginError::new(format!("unknown operation: turn.{op}"))),
        }
    }

    pub async fn call_model(&self, op: &str, args: Value) -> OpResult {
        match op {
            "complete" => self.complete(args).await,
            "list" => Ok(json!(self.plugins.models().await)),
            _ => Err(PluginError::new(format!("unknown operation: model.{op}"))),
        }
    }

    async fn complete(&self, mut args: Value) -> OpResult {
        let turn_id = args
            .get("turn_id")
            .and_then(Value::as_str)
            .map(|id| TurnId(id.into()));
        if let Some(object) = args.as_object_mut() {
            object.remove("turn_id");
        }
        let (cancel, _cancel_on_drop) = if let Some(turn_id) = &turn_id {
            (self.active(turn_id)?.cancel, None)
        } else {
            let cancel = CancellationToken::new();
            (cancel.clone(), Some(cancel.drop_guard()))
        };
        Ok(json!(
            self.generate(args::parse(args)?, false, turn_id, &cancel).await?
        ))
    }

    pub fn active(&self, id: &TurnId) -> OpResult<ActiveTurn> {
        self.current()
            .filter(|turn| &turn.id == id)
            .ok_or_else(PluginError::aborted)
    }

    fn running_turn(&self, args: &Value) -> OpResult<ActiveTurn> {
        let turn = self.active(&TurnId(args::text(args, "turn_id")?))?;
        if turn.cancel.is_cancelled() {
            return Err(PluginError::aborted());
        }
        Ok(turn)
    }

    pub async fn run(self: Arc<Self>, resumed: Option<TurnId>) {
        if let Some(id) = resumed {
            let cancel = self.begin_turn(&id);
            self.run_turn(id, cancel).await;
        }
        loop {
            while self.hub.read(|s| !s.queue.is_empty()) {
                let turn_id = TurnId::generate();
                let cancel = self.begin_turn(&turn_id);
                let started = self.hub.commit_if(|s| {
                    (!s.queue.is_empty()).then(|| Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                });
                match started {
                    Ok(true) => {}
                    Ok(false) => {
                        *self.active.lock().unwrap() = None;
                        break;
                    }
                    Err(error) => {
                        *self.active.lock().unwrap() = None;
                        tracing::error!("cannot start a turn: {error}");
                        return;
                    }
                }
                if let Err(error) = self.take_queued(&turn_id) {
                    *self.active.lock().unwrap() = None;
                    tracing::error!("cannot record the queued input: {error}");
                    return;
                }
                self.run_turn(turn_id, cancel).await;
            }
            tokio::select! {
                () = self.work.notified() => {}
                () = self.shutdown.cancelled() => return,
            }
        }
    }

    fn begin_turn(&self, id: &TurnId) -> CancellationToken {
        let cancel = self.shutdown.child_token();
        *self.active.lock().unwrap() = Some(ActiveTurn {
            id: id.clone(),
            cancel: cancel.clone(),
        });
        cancel
    }

    async fn run_turn(&self, id: TurnId, cancel: CancellationToken) {
        let telemetry = self.telemetry.start_turn(&id);
        let result = self.drive(&id, &cancel).await;
        if self.shutdown.is_cancelled() {
            return future::pending().await;
        }
        let cancelled = cancel.is_cancelled();
        cancel.cancel();
        let outcome = match result {
            _ if cancelled => TurnOutcome::Cancelled,
            Ok(()) => TurnOutcome::Completed,
            Err(e) if e.name == "TurnIncompleteError" => TurnOutcome::Incomplete { reason: e.message },
            Err(e) => TurnOutcome::Failed { error: e.message },
        };
        self.tools
            .settle_recent_calls(ToolStatus::Cancelled, "the turn ended before this call ran", &id);
        let journal_error = match self.hub.commit(Event::TurnFinished {
            turn_id: id.clone(),
            outcome: outcome.clone(),
        }) {
            Ok(_) => None,
            Err(error) => {
                tracing::error!("cannot finish the turn in the journal: {error}");
                Some(error)
            }
        };
        if journal_error.is_none() {
            let _ = self
                .plugins
                .run_hooks(
                    "turn.after",
                    json!({"turn_id": id, "outcome": outcome}),
                    &self.shutdown,
                )
                .await;
        }
        *self.active.lock().unwrap() = None;
        finish_turn(telemetry, &outcome, journal_error.as_deref());
        self.telemetry.end_turn(&id);
    }

    async fn drive(&self, id: &TurnId, cancel: &CancellationToken) -> OpResult<()> {
        let plugins = self.plugins.clone();
        // Abandoning a plugin halfway through loading would leave it neither loaded nor failed.
        let activation = tokio::spawn(async move { plugins.activate_for_turn().await });
        tokio::select! {
            _ = activation => {}
            () = cancel.cancelled() => return Err(PluginError::aborted()),
        }
        let _ = self
            .plugins
            .run_hooks("turn.before", json!({"turn_id": id}), cancel)
            .await;
        let name = self.plugins.config().slots.agent_loop.clone();
        let agent_loop = self
            .plugins
            .slot(Kind::Loop, &name)
            .ok_or_else(|| PluginError::new(format!("plugin {name} does not provide an agent loop")))?;
        self.plugins
            .invoke(&agent_loop, "run", json!({"turn_id": id}), cancel)
            .await
            .map(drop)
    }

    fn take_queued(&self, turn_id: &TurnId) -> Result<usize, String> {
        let queue = self.hub.read(|s| s.queue.clone());
        for prompt in &queue {
            // The message first: a crash between the two repeats a prompt instead of losing it.
            let message = ChatMessage {
                id: MessageId::generate(),
                role: Role::User,
                blocks: prompt.blocks.clone(),
                created_at: now_ms(),
                prompt_id: Some(prompt.id.clone()),
                turn_id: Some(turn_id.clone()),
                model: None,
                usage: None,
                stop_reason: None,
            };
            self.hub.commit(Event::MessageFinished { message })?;
            self.hub.commit(Event::PromptDequeued {
                prompt_id: prompt.id.clone(),
                turn_id: Some(turn_id.clone()),
            })?;
        }
        Ok(queue.len())
    }

    async fn build_context(&self, cancel: &CancellationToken, turn_id: Option<&TurnId>) -> OpResult {
        Ok(self.build_context_inner(cancel, turn_id, true, None).await?.value)
    }

    async fn build_context_inner(
        &self,
        cancel: &CancellationToken,
        turn_id: Option<&TurnId>,
        expand_reused_messages: bool,
        tools: Option<&[Value]>,
    ) -> OpResult<BuiltContext> {
        let name = self.plugins.config().slots.context.clone();
        let context = self
            .plugins
            .slot(Kind::Context, &name)
            .ok_or_else(|| PluginError::new(format!("plugin {name} does not provide a context")))?;
        let cover = self
            .context_cover
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(entry, _)| *entry == context.id)
            .map(|(_, id)| id.clone());
        let (messages_json, covered) = self.hub.read(|s| s.model_messages_json_after(cover.as_ref()))?;
        let mut request = String::with_capacity(messages_json.len() + 96);
        request.push_str("{\"messages\":");
        request.push_str(&messages_json);
        request.push_str(",\"covered\":");
        request.push_str(if covered { "true" } else { "false" });
        if let Some(turn_id) = turn_id {
            request.push_str(",\"turn_id\":");
            request.push_str(&serde_json::to_string(turn_id.as_str())?);
        }
        if let Some(tools) = tools {
            request.push_str(",\"tools\":");
            request.push_str(&serde_json::to_string(tools)?);
        }
        request.push('}');
        let mut built = self
            .plugins
            .invoke_serialized(&context, "build", request, cancel)
            .await?;
        let reused = built
            .as_object_mut()
            .and_then(|object| object.remove("reuse_messages"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
            && built["messages"].is_null();
        let reused_messages_json = reused.then_some(messages_json);
        if reused && expand_reused_messages {
            built["messages"] = serde_json::from_str(reused_messages_json.as_deref().expect("reused above"))?;
        }
        let cover = built
            .get("covers_until")
            .and_then(Value::as_str)
            .map(|id| (context.id, MessageId(id.into())));
        *self.context_cover.lock().unwrap() = cover;
        Ok(BuiltContext {
            value: built,
            reused_messages_json,
        })
    }

    async fn generate(
        &self,
        mut request: GenerateRequest,
        live: bool,
        turn_id: Option<TurnId>,
        cancel: &CancellationToken,
    ) -> OpResult<ChatMessage> {
        let mut model = request
            .model
            .take()
            .or_else(|| self.hub.read(|s| s.meta.model.clone()))
            .ok_or_else(|| {
                PluginError::new("no model is set; use /model provider/name or set `model` in config.json")
            })?;
        if request.effort.is_none() {
            request.effort = self.hub.read(|s| s.meta.effort.clone());
        }
        let reused_messages_json = if live {
            self.prepare_request(&mut model, &mut request, turn_id.as_ref(), cancel)
                .await?
        } else {
            None
        };
        let (provider_name, name) = model
            .split_once('/')
            .ok_or_else(|| PluginError::new(format!("{model} is not written as provider/model")))?;
        let provider = self.plugins.provider(provider_name).await?;
        let parent = turn_id
            .as_ref()
            .and_then(|turn_id| self.telemetry.turn_context(turn_id));
        let metrics = telemetry::attrs(json!({
            "provider": provider_name,
            "model": name,
        }));
        let span = self.telemetry.start_child(
            parent,
            "rholet.ai.request",
            telemetry::attrs(json!({
                "provider": provider_name,
                "api": provider.offer.spec["api"].as_str().unwrap_or(&provider.plugin),
                "model": name,
            })),
        );

        let message = ChatMessage {
            id: MessageId::generate(),
            role: Role::Assistant,
            blocks: Vec::new(),
            created_at: now_ms(),
            prompt_id: None,
            turn_id,
            model: Some(model.clone()),
            usage: None,
            stop_reason: None,
        };
        if live {
            self.hub
                .commit(Event::MessageStarted {
                    message: message.clone(),
                })
                .map_err(PluginError::new)?;
        }
        let stream = self.streams.open(streams::Stream {
            message,
            live,
            telemetry: streams::ModelTelemetry {
                span,
                first_chunk_ms: None,
                response_id: None,
                metrics,
            },
        });
        let result = if let Some(messages_json) = reused_messages_json {
            let args = serialized_stream_args(stream.id, name, &request, &messages_json)?;
            self.plugins
                .invoke_serialized(&provider, "stream", args, cancel)
                .await
        } else {
            let args = json!({"stream_id": stream.id, "request": {
                "model": name, "system": request.system, "messages": request.messages, "tools": request.tools,
                "max_tokens": request.max_tokens, "effort": request.effort,
            }});
            self.plugins.invoke(&provider, "stream", args, cancel).await
        };
        let stream = stream.take().ok_or_else(PluginError::aborted)?;
        let message = stream.message;
        let telemetry = stream.telemetry;
        let error = match result {
            Ok(_) if !message.blocks.is_empty() => None,
            Ok(_) => Some(PluginError {
                retryable: true,
                ..PluginError::new("the model returned an empty response")
            }),
            Err(e) => Some(e),
        };
        finish_model(telemetry, &message, error.as_ref());
        self.finish_message(message, live, error)
    }

    /// Runs the hooks and builds the context. When the context reuses the messages of the session, returns
    /// them serialized, to be sent in place of `request.messages`.
    async fn prepare_request(
        &self,
        model: &mut String,
        request: &mut GenerateRequest,
        turn_id: Option<&TurnId>,
        cancel: &CancellationToken,
    ) -> OpResult<Option<String>> {
        let mut reused_messages_json = None;
        let prepared = self
            .plugins
            .run_hooks_lazy(
                "model.prepare",
                || json!({"tools": request.tools.clone()}),
                cancel,
            )
            .await
            .map_err(PluginError::new)?;
        if let Some(mut prepared) = prepared
            && let Some(tools) = prepared.get_mut("tools").map(Value::take)
        {
            request.tools = serde_json::from_value(tools)?;
        }
        if request.messages.is_null() {
            let context = self
                .build_context_inner(cancel, turn_id, false, Some(&request.tools))
                .await?;
            reused_messages_json = context.reused_messages_json;
            if reused_messages_json.is_none() {
                if !context.value["messages"].is_array() {
                    return Err(PluginError::new("the context plugin returned no messages"));
                }
                request.messages = context.value["messages"].clone();
            }
            if request.system.is_empty() {
                request.system = context.value["system"].as_str().unwrap_or_default().into();
            }
        }
        let patched = self
            .plugins
            .run_hooks_lazy(
                "model.before",
                || {
                    let messages = if request.messages.is_null() {
                        reused_messages_json
                            .as_deref()
                            .map(|json| serde_json::from_str(json).expect("the host serialized the messages"))
                            .unwrap_or(Value::Null)
                    } else {
                        request.messages.clone()
                    };
                    json!({
                        "model": model, "system": request.system, "messages": messages, "tools": request.tools,
                        "max_tokens": request.max_tokens, "effort": request.effort,
                    })
                },
                cancel,
            )
            .await
            .map_err(PluginError::new)?;
        if let Some(mut patched) = patched {
            let messages_changed = match reused_messages_json.as_deref() {
                Some(json) => !serialized_json_eq(&patched["messages"], json),
                None => patched["messages"] != request.messages,
            };
            if messages_changed {
                reused_messages_json = None;
            }
            *model = patched["model"].as_str().unwrap_or(model).to_owned();
            *request = serde_json::from_value(patched.take())?;
        }
        Ok(reused_messages_json)
    }

    fn finish_message(
        &self,
        mut message: ChatMessage,
        live: bool,
        error: Option<PluginError>,
    ) -> OpResult<ChatMessage> {
        let Some(error) = error else {
            if live {
                self.hub
                    .commit(Event::MessageFinished {
                        message: message.clone(),
                    })
                    .map_err(PluginError::new)?;
            }
            return Ok(message);
        };
        if live {
            message
                .blocks
                .retain(|b| matches!(b, Block::Text { text } if !text.trim().is_empty()));
            let event = if error.is_abort() && !message.blocks.is_empty() {
                message.stop_reason = Some("cancelled".into());
                Event::MessageFinished { message }
            } else {
                Event::MessageDiscarded {
                    message_id: message.id,
                }
            };
            self.hub.commit(event).map_err(PluginError::new)?;
        }
        Err(error)
    }
}

/// Compares a value with the host's earlier serialization of it. Key-order differences only make
/// this return false, which safely disables the reuse optimization without changing behavior.
#[allow(clippy::cmp_owned)]
fn serialized_json_eq(value: &Value, json: &str) -> bool {
    value.to_string() == json
}

fn serialized_stream_args(
    stream_id: u32,
    model: &str,
    request: &GenerateRequest,
    messages_json: &str,
) -> OpResult<String> {
    let mut request_json = String::with_capacity(messages_json.len() + 1024);
    request_json.push('{');
    let mut first = true;
    push_json_field(&mut request_json, &mut first, "model", model)?;
    push_json_field(&mut request_json, &mut first, "system", &request.system)?;
    if !first {
        request_json.push(',');
    }
    request_json.push_str("\"messages\":");
    request_json.push_str(messages_json);
    first = false;
    push_json_field(&mut request_json, &mut first, "tools", &request.tools)?;
    push_json_field(&mut request_json, &mut first, "max_tokens", request.max_tokens)?;
    push_json_field(&mut request_json, &mut first, "effort", &request.effort)?;
    request_json.push('}');
    Ok(format!(
        "{{\"stream_id\":{stream_id},\"request\":{request_json}}}"
    ))
}

fn push_json_field<T: Serialize>(
    output: &mut String,
    first: &mut bool,
    key: &str,
    value: T,
) -> serde_json::Result<()> {
    if !*first {
        output.push(',');
    }
    output.push_str(&serde_json::to_string(key)?);
    output.push(':');
    output.push_str(&serde_json::to_string(&value)?);
    *first = false;
    Ok(())
}

fn finish_turn(telemetry: telemetry::Span, outcome: &TurnOutcome, journal_error: Option<&str>) {
    let (kind, detail) = match outcome {
        TurnOutcome::Completed => ("completed", None),
        TurnOutcome::Cancelled => ("cancelled", None),
        TurnOutcome::Interrupted => ("interrupted", None),
        TurnOutcome::Incomplete { reason } => ("incomplete", Some(("reason", reason.as_str()))),
        TurnOutcome::Failed { error } => ("failed", Some(("error", error.as_str()))),
    };
    let mut end = telemetry::attrs(json!({"outcome": kind}));
    if let Some((key, value)) = detail {
        end.insert(key.into(), telemetry::bounded_error(value).into());
    }
    let error = journal_error.map(|message| telemetry::ErrorStatus {
        name: "journal_error".into(),
        message: telemetry::bounded_error(message),
    });
    let status = match (outcome, error) {
        (_, Some(error)) => telemetry::SpanStatus::Error { error: Some(error) },
        (TurnOutcome::Failed { error }, None) => telemetry::SpanStatus::Error {
            error: Some(telemetry::ErrorStatus {
                name: "turn_error".into(),
                message: telemetry::bounded_error(error),
            }),
        },
        _ => telemetry::SpanStatus::Ok,
    };
    telemetry.finish(end, status);
}

/// Records the shape of each block, but none of its content.
fn record_blocks(span: &mut telemetry::Span, message: &ChatMessage) {
    for (index, block) in message.blocks.iter().enumerate() {
        let (kind, chars, tool) = match block {
            Block::Text { text } => ("text", telemetry::utf16_len(text), None),
            Block::Thinking { text, .. } => ("thinking", telemetry::utf16_len(text), None),
            Block::ToolCall { name, input, .. } => (
                "tool_call",
                serde_json::to_string(input).map_or(0, |input| telemetry::utf16_len(&input)),
                Some(name.as_str()),
            ),
            Block::Image { .. } => continue,
        };
        let mut event = telemetry::attrs(json!({
            "type": kind,
            "index": index,
            "chars": chars,
        }));
        if let Some(tool) = tool {
            event.insert("tool".into(), tool.into());
        }
        span.add_event("rholet.ai.block", event);
    }
}

fn finish_model(mut telemetry: streams::ModelTelemetry, message: &ChatMessage, error: Option<&PluginError>) {
    record_blocks(&mut telemetry.span, message);
    let stop = normalized_stop(message, error);
    let mut end = telemetry::attrs(json!({"stop": stop}));
    if let Some(response_id) = &telemetry.response_id {
        end.insert("response.id".into(), response_id.clone().into());
    }
    if let Some(usage) = message.usage {
        end.insert("usage.input".into(), usage.input_tokens.into());
        end.insert("usage.output".into(), usage.output_tokens.into());
        end.insert("usage.cache_read".into(), usage.cache_read_tokens.into());
        end.insert("usage.cache_write".into(), usage.cache_write_tokens.into());
    }

    let mut duration = telemetry.metrics.clone();
    duration.insert("stop".into(), stop.clone().into());
    telemetry.span.record_metric(
        "histogram",
        "rholet.ai.request.duration",
        "ms",
        telemetry.span.elapsed_ms(),
        duration,
    );
    if let Some(first_chunk_ms) = telemetry.first_chunk_ms {
        telemetry.span.record_metric(
            "histogram",
            "rholet.ai.first_chunk.duration",
            "ms",
            first_chunk_ms,
            telemetry.metrics.clone(),
        );
    }
    if let Some(usage) = message.usage {
        for (kind, value) in [
            ("input", usage.input_tokens),
            ("output", usage.output_tokens),
            ("cache_read", usage.cache_read_tokens),
            ("cache_write", usage.cache_write_tokens),
        ] {
            let mut attributes = telemetry.metrics.clone();
            attributes.insert("kind".into(), kind.into());
            telemetry
                .span
                .record_metric("counter", "rholet.ai.tokens", "token", value as f64, attributes);
        }
    }

    let status = match error {
        Some(error) if !error.is_abort() => telemetry::SpanStatus::Error {
            error: Some(telemetry::ErrorStatus {
                name: "provider_error".into(),
                message: telemetry::bounded_error(&error.message),
            }),
        },
        _ if stop == "error" => telemetry::SpanStatus::Error {
            error: Some(telemetry::ErrorStatus {
                name: "provider_error".into(),
                message: "the provider reported an error".into(),
            }),
        },
        _ => telemetry::SpanStatus::Ok,
    };
    telemetry.span.finish(end, status);
}

fn normalized_stop(message: &ChatMessage, error: Option<&PluginError>) -> String {
    if error.is_some_and(PluginError::is_abort) || message.stop_reason.as_deref() == Some("cancelled") {
        return "aborted".into();
    }
    if error.is_some() {
        return "error".into();
    }
    match message.stop_reason.as_deref() {
        Some("end_turn" | "stop" | "pause_turn" | "stop_sequence") | None => "stop".into(),
        Some("max_tokens" | "length") => "length".into(),
        Some("tool_use" | "tool_calls") => "toolUse".into(),
        Some("cancelled" | "aborted") => "aborted".into(),
        Some("error" | "refusal" | "sensitive") => "error".into(),
        Some(other) => other.into(),
    }
}
