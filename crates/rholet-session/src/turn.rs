use crate::{
    session::{ActiveTurn, ModelTelemetry, Session, Stream},
    telemetry::{ErrorStatus, SpanStatus, attrs, bounded_error, utf16_len},
};
use rholet_plugin::{PluginError, host::OpResult, registry::Kind};
use rholet_protocol::{Block, ChatMessage, Event, MessageId, Role, ToolStatus, TurnId, TurnOutcome, now_ms};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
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

struct OpenStream<'a> {
    session: &'a Session,
    id: u32,
}

impl OpenStream<'_> {
    fn take(&self) -> Option<Stream> {
        self.session.streams.lock().unwrap().remove(&self.id)
    }
}

impl Drop for OpenStream<'_> {
    fn drop(&mut self) {
        self.take();
    }
}

impl Session {
    pub async fn run_turns(self: Arc<Self>, resumed: Option<TurnId>) {
        if let Some(id) = resumed {
            self.run_turn(id).await;
        }
        loop {
            while self.hub.read(|s| !s.queue.is_empty()) {
                let turn_id = TurnId::generate();
                if let Err(error) = self.hub.commit(Event::TurnStarted {
                    turn_id: turn_id.clone(),
                }) {
                    tracing::error!("cannot start a turn: {error}");
                    return;
                }
                if let Err(error) = self.take_queued(&turn_id) {
                    tracing::error!("cannot record the queued input: {error}");
                    return;
                }
                self.run_turn(turn_id).await;
            }
            tokio::select! {
                () = self.work.notified() => {}
                () = self.shutdown.cancelled() => return,
            }
        }
    }

    async fn run_turn(self: &Arc<Self>, id: TurnId) {
        let cancel = self.shutdown.child_token();
        *self.turn.lock().unwrap() = Some(ActiveTurn {
            id: id.clone(),
            cancel: cancel.clone(),
        });
        let telemetry = self.telemetry.start_turn(&id);
        let result = self.drive(&id, &cancel).await;
        let cancelled = cancel.is_cancelled();
        cancel.cancel();
        let outcome = match result {
            _ if cancelled => TurnOutcome::Cancelled,
            Ok(()) => TurnOutcome::Completed,
            Err(e) if e.name == "TurnIncompleteError" => TurnOutcome::Incomplete { reason: e.message },
            Err(e) => TurnOutcome::Failed { error: e.message },
        };
        self.settle_calls(ToolStatus::Cancelled, "the turn ended before this call ran");
        *self.turn.lock().unwrap() = None;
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
                .run_hooks(
                    "turn.after",
                    json!({"turn_id": id, "outcome": outcome}),
                    &self.shutdown,
                )
                .await;
        }
        finish_turn(telemetry, &outcome, journal_error.as_deref());
        self.telemetry.end_turn(&id);
    }

    async fn drive(self: &Arc<Self>, id: &TurnId, cancel: &CancellationToken) -> OpResult<()> {
        let session = self.clone();
        // Abandoning a plugin halfway through loading would leave it neither loaded nor failed.
        let activation = tokio::spawn(async move { session.activate_for_turn().await });
        tokio::select! {
            _ = activation => {}
            () = cancel.cancelled() => return Err(PluginError::aborted()),
        }
        let _ = self
            .run_hooks("turn.before", json!({"turn_id": id}), cancel)
            .await;
        let name = self.config().slots.agent_loop.clone();
        let agent_loop = self
            .slot(Kind::Loop, &name)
            .ok_or_else(|| PluginError::new(format!("plugin {name} does not provide an agent loop")))?;
        self.invoke(&agent_loop, "run", json!({"turn_id": id}), cancel)
            .await
            .map(drop)
    }

    pub fn take_queued(&self, turn_id: &TurnId) -> Result<usize, String> {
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

    pub async fn build_context(
        self: &Arc<Self>,
        cancel: &CancellationToken,
        turn_id: Option<&TurnId>,
    ) -> OpResult {
        let name = self.config().slots.context.clone();
        let context = self
            .slot(Kind::Context, &name)
            .ok_or_else(|| PluginError::new(format!("plugin {name} does not provide a context")))?;
        let cover = self
            .context_cover
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(entry, _)| *entry == context.id)
            .map(|(_, id)| id.clone());
        let (messages, covered) = self.hub.read(|s| s.model_messages_after(cover.as_ref()));
        let mut request = json!({"messages": messages, "covered": covered});
        if let Some(turn_id) = turn_id {
            request["turn_id"] = turn_id.as_str().into();
        }
        let built = self.invoke(&context, "build", request, cancel).await?;
        let cover = built
            .get("covers_until")
            .and_then(Value::as_str)
            .map(|id| (context.id, MessageId(id.into())));
        *self.context_cover.lock().unwrap() = cover;
        Ok(built)
    }

    pub async fn generate(
        self: &Arc<Self>,
        mut request: GenerateRequest,
        live: bool,
        turn_id: Option<TurnId>,
        cancel: &CancellationToken,
    ) -> OpResult<ChatMessage> {
        static NEXT_STREAM: AtomicU32 = AtomicU32::new(1);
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
        if live {
            if request.messages.is_null() {
                let context = self.build_context(cancel, turn_id.as_ref()).await?;
                if !context["messages"].is_array() {
                    return Err(PluginError::new("the context plugin returned no messages"));
                }
                if request.system.is_empty() {
                    request.system = context["system"].as_str().unwrap_or_default().into();
                }
                request.messages = context["messages"].clone();
            }
            let payload = json!({
                "model": model, "system": request.system, "messages": request.messages, "tools": request.tools,
                "max_tokens": request.max_tokens, "effort": request.effort,
            });
            let mut patched = self
                .run_hooks("model.before", payload, cancel)
                .await
                .map_err(PluginError::new)?;
            model = patched["model"].as_str().unwrap_or(&model).to_owned();
            request = serde_json::from_value(patched.take())?;
        }
        if request.effort.as_deref() == Some("default") {
            request.effort = None;
        }
        let (provider_name, name) = model
            .split_once('/')
            .ok_or_else(|| PluginError::new(format!("{model} is not written as provider/model")))?;
        let provider = self.provider(provider_name).await?;
        let parent = turn_id
            .as_ref()
            .and_then(|turn_id| self.telemetry.turn_context(turn_id));
        let metrics = attrs(json!({
            "provider": provider_name,
            "model": name,
        }));
        let span = self.telemetry.start_child(
            parent,
            "rholet.ai.request",
            attrs(json!({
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
        let message_id = message.id.clone();
        if live {
            self.hub
                .commit(Event::MessageStarted {
                    message: message.clone(),
                })
                .map_err(PluginError::new)?;
        }
        let stream = OpenStream {
            session: self,
            id: NEXT_STREAM.fetch_add(1, Ordering::Relaxed),
        };
        self.streams.lock().unwrap().insert(
            stream.id,
            Stream {
                message,
                live,
                telemetry: ModelTelemetry {
                    span,
                    first_chunk_ms: None,
                    response_id: None,
                    metrics,
                },
            },
        );
        let args = json!({"stream_id": stream.id, "request": {
            "model": name, "system": request.system, "messages": request.messages, "tools": request.tools,
            "max_tokens": request.max_tokens, "effort": request.effort,
        }});
        let result = self.invoke(&provider, "stream", args, cancel).await;
        let stream = stream.take().ok_or_else(PluginError::aborted)?;
        let mut message = stream.message;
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
                Event::MessageDiscarded { message_id }
            };
            self.hub.commit(event).map_err(PluginError::new)?;
        }
        Err(error)
    }
}

fn finish_turn(telemetry: crate::telemetry::Span, outcome: &TurnOutcome, journal_error: Option<&str>) {
    let (kind, detail) = match outcome {
        TurnOutcome::Completed => ("completed", None),
        TurnOutcome::Cancelled => ("cancelled", None),
        TurnOutcome::Interrupted => ("interrupted", None),
        TurnOutcome::Incomplete { reason } => ("incomplete", Some(("reason", reason.as_str()))),
        TurnOutcome::Failed { error } => ("failed", Some(("error", error.as_str()))),
    };
    let mut end = attrs(json!({"outcome": kind}));
    if let Some((key, value)) = detail {
        end.insert(key.into(), bounded_error(value).into());
    }
    let error = journal_error.map(|message| ErrorStatus {
        name: "journal_error".into(),
        message: bounded_error(message),
    });
    let status = match (outcome, error) {
        (_, Some(error)) => SpanStatus::Error { error: Some(error) },
        (TurnOutcome::Failed { error }, None) => SpanStatus::Error {
            error: Some(ErrorStatus {
                name: "turn_error".into(),
                message: bounded_error(error),
            }),
        },
        _ => SpanStatus::Ok,
    };
    telemetry.finish(end, status);
}

fn finish_model(mut telemetry: ModelTelemetry, message: &ChatMessage, error: Option<&PluginError>) {
    for (index, block) in message.blocks.iter().enumerate() {
        let (kind, chars, tool) = match block {
            Block::Text { text } => ("text", utf16_len(text), None),
            Block::Thinking { text, .. } => ("thinking", utf16_len(text), None),
            Block::ToolCall { name, input, .. } => (
                "tool_call",
                serde_json::to_string(input).map_or(0, |input| utf16_len(&input)),
                Some(name.as_str()),
            ),
            Block::Image { .. } => continue,
        };
        let mut event = attrs(json!({
            "type": kind,
            "index": index,
            "chars": chars,
        }));
        if let Some(tool) = tool {
            event.insert("tool".into(), tool.into());
        }
        telemetry.span.add_event("rholet.ai.block", event);
    }

    let stop = normalized_stop(message, error);
    let mut end = attrs(json!({"stop": stop}));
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
        Some(error) if !error.is_abort() => SpanStatus::Error {
            error: Some(ErrorStatus {
                name: "provider_error".into(),
                message: bounded_error(&error.message),
            }),
        },
        _ if stop == "error" => SpanStatus::Error {
            error: Some(ErrorStatus {
                name: "provider_error".into(),
                message: "the provider reported an error".into(),
            }),
        },
        _ => SpanStatus::Ok,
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
