//! What tools and models produce while they run.

use crate::{session::Session, telemetry::attrs};
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{Block, CallId, DeltaKind, Event, MAX_LIVE_OUTPUT, Usage, keep_tail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc::UnboundedReceiver;

const OUTPUT_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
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

impl Session {
    pub fn stream_event(&self, id: u32, event: StreamEvent) -> OpResult<()> {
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

    pub fn buffer_output(&self, call_id: CallId, text: &str) {
        let mut outputs = self.outputs.lock().unwrap();
        let fresh = !outputs.contains_key(&call_id);
        let buffer = outputs.entry(call_id.clone()).or_default();
        buffer.push_str(text);
        keep_tail(buffer, MAX_LIVE_OUTPUT);
        if fresh {
            let _ = self.flushes.send(call_id);
        }
    }

    pub async fn publish_outputs(self: Arc<Self>, mut due: UnboundedReceiver<CallId>) {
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
