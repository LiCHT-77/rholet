//! Delivers the events of the session to the plugins that listen to them.

use crate::hub;
use crate::lane;
use crate::plugins;
use rholet_plugin::registry::Entry;
use rholet_protocol::{EventEnvelope, NoticeLevel};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Listeners {
    pub hub: Arc<hub::Hub>,
    pub plugins: Arc<plugins::Plugins>,
    pub shutdown: CancellationToken,
}

impl Listeners {
    pub fn start(self) {
        let Some(mut events) = self.hub.tap() else { return };
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                for listener in self.plugins.listeners(event.event.kind()) {
                    self.deliver(&listener, &event);
                }
            }
        });
    }

    fn deliver(&self, listener: &Entry, event: &EventEnvelope) {
        let (lane, opened) = self.plugins.lanes.open(listener);
        if opened {
            tokio::spawn(self.clone().run(listener.clone(), lane.clone()));
        }
        match lane.push(event.clone()) {
            lane::EventLanePush::Queued => lane.overflow_notified.store(false, Ordering::Relaxed),
            lane::EventLanePush::VolatileDropped => {
                tracing::debug!(
                    plugin = listener.plugin,
                    seq = event.seq,
                    kind = event.event.kind(),
                    "dropping a volatile event for a slow listener"
                );
            }
            lane::EventLanePush::DurableOverflow(event) => {
                if event.event.kind() != "notice" && !lane.overflow_notified.swap(true, Ordering::Relaxed) {
                    self.hub.notify(
                        &listener.plugin,
                        NoticeLevel::Warning,
                        format!(
                            "the {} event listener is too slow and missed {} at sequence {}; resynchronize by replaying session.events from the beginning",
                            listener.offer.name,
                            event.event.kind(),
                            event.seq
                        ),
                    );
                }
            }
            lane::EventLanePush::Closed => {
                tracing::warn!(plugin = listener.plugin, "cannot queue a plugin event");
            }
        }
    }

    async fn run(self, listener: Entry, lane: Arc<lane::EventLane>) {
        while let Some(event) = lane.next().await {
            if !self.plugins.is_registered(&listener) {
                break;
            }
            if let Err(e) = self
                .plugins
                .invoke(&listener, "run", json!(event.clone()), &self.shutdown)
                .await
                && self.plugins.is_registered(&listener)
            {
                tracing::warn!(
                    plugin = listener.plugin,
                    seq = event.seq,
                    kind = event.event.kind(),
                    "an event listener failed: {e}"
                );
                if event.event.is_durable() && event.event.kind() != "notice" {
                    self.hub.notify(
                        &listener.plugin,
                        NoticeLevel::Warning,
                        format!(
                            "the {} event listener missed {} at sequence {}: {e}; resynchronize by replaying session.events from the beginning",
                            listener.offer.name,
                            event.event.kind(),
                            event.seq
                        ),
                    );
                }
            }
        }
        self.plugins.lanes.close(&listener);
    }
}
