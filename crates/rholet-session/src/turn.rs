use crate::session::{ActiveTurn, Session, Stream};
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
}

struct OpenStream<'a> {
    session: &'a Session,
    id: u32,
}

impl OpenStream<'_> {
    fn take(&self) -> Option<ChatMessage> {
        self.session
            .streams
            .lock()
            .unwrap()
            .remove(&self.id)
            .map(|s| s.message)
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
        if let Err(error) = self.hub.commit(Event::TurnFinished {
            turn_id: id.clone(),
            outcome: outcome.clone(),
        }) {
            tracing::error!("cannot finish the turn in the journal: {error}");
            return;
        }
        let _ = self
            .run_hooks(
                "turn.after",
                json!({"turn_id": id, "outcome": outcome}),
                &self.shutdown,
            )
            .await;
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

    pub async fn build_context(self: &Arc<Self>, cancel: &CancellationToken) -> OpResult {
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
        let built = self
            .invoke(
                &context,
                "build",
                json!({"messages": messages, "covered": covered}),
                cancel,
            )
            .await?;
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
        if live {
            if request.messages.is_null() {
                let context = self.build_context(cancel).await?;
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
                "max_tokens": request.max_tokens,
            });
            let mut patched = self
                .run_hooks("model.before", payload, cancel)
                .await
                .map_err(PluginError::new)?;
            model = patched["model"].as_str().unwrap_or(&model).to_owned();
            request = serde_json::from_value(patched.take())?;
        }
        let (provider, name) = model
            .split_once('/')
            .ok_or_else(|| PluginError::new(format!("{model} is not written as provider/model")))?;
        let provider = self.provider(provider).await?;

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
        self.streams
            .lock()
            .unwrap()
            .insert(stream.id, Stream { message, live });
        let args = json!({"stream_id": stream.id, "request": {
            "model": name, "system": request.system, "messages": request.messages, "tools": request.tools,
            "max_tokens": request.max_tokens,
        }});
        let result = self.invoke(&provider, "stream", args, cancel).await;
        let mut message = stream.take().ok_or_else(PluginError::aborted)?;
        let error = match result {
            Ok(_) if !message.blocks.is_empty() => {
                if live {
                    self.hub
                        .commit(Event::MessageFinished {
                            message: message.clone(),
                        })
                        .map_err(PluginError::new)?;
                }
                return Ok(message);
            }
            Ok(_) => PluginError {
                retryable: true,
                ..PluginError::new("the model returned an empty response")
            },
            Err(e) => e,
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
