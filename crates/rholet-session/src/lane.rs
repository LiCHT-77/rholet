use rholet_protocol::EventEnvelope;
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

pub struct EventLane {
    events: Mutex<VecDeque<EventEnvelope>>,
    wake: Notify,
    capacity: usize,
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
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
            capacity,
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
        if events.len() >= self.capacity {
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

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }
}
