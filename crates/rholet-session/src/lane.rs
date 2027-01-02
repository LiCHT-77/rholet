use rholet_plugin::registry::Entry;
use rholet_protocol::EventEnvelope;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

const MAX_QUEUED_EVENTS: usize = 16;

pub struct EventLane {
    events: Mutex<VecDeque<EventEnvelope>>,
    wake: Notify,
    closed: AtomicBool,
    /// Set after the first durable event overflow reported to the user, reset when the lane catches up.
    pub overflow_notified: AtomicBool,
}

pub enum EventLanePush {
    Queued,
    VolatileDropped,
    DurableOverflow(Box<EventEnvelope>),
    Closed,
}

impl EventLane {
    fn new() -> Self {
        Self {
            events: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
            closed: AtomicBool::new(false),
            overflow_notified: AtomicBool::new(false),
        }
    }

    /// Queues an event within the lane's memory bound. Volatile streaming events may be dropped or
    /// evicted, but a durable state transition displaces them so completion and approval events are
    /// not starved by streaming text.
    pub fn push(&self, event: EventEnvelope) -> EventLanePush {
        if self.closed.load(Ordering::Relaxed) {
            return EventLanePush::Closed;
        }
        let durable = event.event.is_durable();
        let mut events = self.events.lock().unwrap();
        if events.len() >= MAX_QUEUED_EVENTS {
            if !durable {
                return EventLanePush::VolatileDropped;
            }
            let Some(volatile) = events.iter().position(|queued| !queued.event.is_durable()) else {
                return EventLanePush::DurableOverflow(Box::new(event));
            };
            events.remove(volatile);
        }
        events.push_back(event);
        drop(events);
        self.wake.notify_one();
        EventLanePush::Queued
    }

    pub async fn next(&self) -> Option<EventEnvelope> {
        loop {
            if let Some(event) = self.events.lock().unwrap().pop_front() {
                return Some(event);
            }
            if self.closed.load(Ordering::Relaxed) {
                return None;
            }
            self.wake.notified().await;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }
}

#[derive(Default)]
pub struct EventLanes(Mutex<HashMap<String, Arc<EventLane>>>);

impl EventLanes {
    /// Returns the lane of a listener, and whether it was opened by this call.
    pub fn open(&self, listener: &Entry) -> (Arc<EventLane>, bool) {
        let mut lanes = self.0.lock().unwrap();
        let mut opened = false;
        let lane = lanes.entry(key(listener)).or_insert_with(|| {
            opened = true;
            Arc::new(EventLane::new())
        });
        (lane.clone(), opened)
    }

    pub fn close(&self, listener: &Entry) {
        if let Some(lane) = self.0.lock().unwrap().remove(&key(listener)) {
            lane.close();
        }
    }
}

fn key(listener: &Entry) -> String {
    format!("{}:{}:{}", listener.plugin, listener.offer.name, listener.id)
}
