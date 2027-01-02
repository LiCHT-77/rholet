//! What models produce while they answer.

use crate::hub;
use crate::telemetry;
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{Block, CallId, ChatMessage, DeltaKind, Event, Usage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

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

pub struct Stream {
    pub message: ChatMessage,
    pub live: bool,
    pub telemetry: ModelTelemetry,
}

pub struct ModelTelemetry {
    pub span: telemetry::Span,
    pub first_chunk_ms: Option<f64>,
    pub response_id: Option<String>,
    pub metrics: telemetry::Attributes,
}

pub struct Streams {
    hub: Arc<hub::Hub>,
    open: Mutex<HashMap<u32, Stream>>,
}

pub struct OpenStream<'a> {
    streams: &'a Streams,
    pub id: u32,
}

impl OpenStream<'_> {
    pub fn take(&self) -> Option<Stream> {
        self.streams.open.lock().unwrap().remove(&self.id)
    }
}

impl Drop for OpenStream<'_> {
    fn drop(&mut self) {
        self.take();
    }
}

impl Streams {
    pub fn new(hub: Arc<hub::Hub>) -> Self {
        Self {
            hub,
            open: Default::default(),
        }
    }

    pub fn open(&self, stream: Stream) -> OpenStream<'_> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.open.lock().unwrap().insert(id, stream);
        OpenStream { streams: self, id }
    }

    pub fn receive(&self, id: u32, event: StreamEvent) -> OpResult<()> {
        let mut streams = self.open.lock().unwrap();
        let stream = streams.get_mut(&id).ok_or_else(PluginError::aborted)?;
        if stream.telemetry.first_chunk_ms.is_none() {
            let elapsed = stream.telemetry.span.elapsed_ms();
            stream.telemetry.first_chunk_ms = Some(elapsed);
            stream
                .telemetry
                .span
                .add_event("rholet.ai.first_chunk", telemetry::attrs(json!({})));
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
}
