//! What tools print while they run.

use crate::hub;
use rholet_protocol::{CallId, Event, MAX_LIVE_OUTPUT, keep_tail};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    time,
};

const OUTPUT_INTERVAL: Duration = Duration::from_millis(40);

pub struct Outputs {
    hub: Arc<hub::Hub>,
    buffers: Mutex<HashMap<CallId, String>>,
    flushes: UnboundedSender<CallId>,
}

impl Outputs {
    pub fn start(hub: Arc<hub::Hub>) -> Arc<Self> {
        let (flushes, due) = mpsc::unbounded_channel();
        let outputs = Arc::new(Self {
            hub,
            buffers: Default::default(),
            flushes,
        });
        tokio::spawn(outputs.clone().publish(due));
        outputs
    }

    pub fn discard(&self, call_id: &CallId) {
        self.buffers.lock().unwrap().remove(call_id);
    }

    pub fn push(&self, call_id: CallId, text: &str) {
        let mut outputs = self.buffers.lock().unwrap();
        let fresh = !outputs.contains_key(&call_id);
        let buffer = outputs.entry(call_id.clone()).or_default();
        buffer.push_str(text);
        keep_tail(buffer, MAX_LIVE_OUTPUT);
        if fresh {
            let _ = self.flushes.send(call_id);
        }
    }

    async fn publish(self: Arc<Self>, mut due: UnboundedReceiver<CallId>) {
        while let Some(call_id) = due.recv().await {
            let outputs = self.clone();
            tokio::spawn(async move {
                time::sleep(OUTPUT_INTERVAL).await;
                let text = outputs.buffers.lock().unwrap().remove(&call_id);
                let _ = outputs.hub.commit_if(|s| {
                    let running = s.tool(&call_id).is_some_and(|run| !run.status.is_finished());
                    let text = text.filter(|text| running && !text.is_empty())?;
                    Some(Event::ToolOutput { call_id, text })
                });
            });
        }
    }
}
