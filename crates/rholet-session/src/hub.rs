use rholet_protocol::{
    Event, EventEnvelope, Message, SessionState, SessionStatus, SessionSummary, Snapshot,
    method::notification, now_ms,
};
use rholet_store::{Journal, journal::compact_events};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Notify, mpsc, watch};

const MAX_QUEUED_EVENTS: usize = 4096;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
#[cfg(not(test))]
const COMPACT_JOURNAL_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(test)]
const COMPACT_JOURNAL_BYTES: u64 = 1024;

pub struct Hub {
    inner: Mutex<Inner>,
    status: watch::Sender<SessionStatus>,
    pub index_dirty: Notify,
}

struct Inner {
    state: SessionState,
    seq: u64,
    updated_at: u64,
    journal: Option<Journal>,
    outboxes: Vec<Weak<Outbox>>,
    tap: Option<mpsc::UnboundedSender<Arc<EventEnvelope>>>,
}

impl Hub {
    pub fn new(state: SessionState, journal: Journal, last: &EventEnvelope) -> Self {
        let status = watch::Sender::new(state.status());
        let inner = Inner {
            state,
            seq: last.seq,
            updated_at: last.at,
            journal: Some(journal),
            outboxes: Vec::new(),
            tap: None,
        };
        Self {
            inner: Mutex::new(inner),
            status,
            index_dirty: Notify::new(),
        }
    }

    pub fn read<T>(&self, f: impl FnOnce(&SessionState) -> T) -> T {
        f(&self.inner.lock().unwrap().state)
    }

    pub fn commit(&self, event: Event) {
        self.commit_if(|_| Some(event));
    }

    pub fn commit_if(&self, decide: impl FnOnce(&SessionState) -> Option<Event>) -> bool {
        let inner = &mut *self.inner.lock().unwrap();
        let (Some(journal), Some(event)) = (&mut inner.journal, decide(&inner.state)) else {
            return false;
        };
        inner.seq += 1;
        inner.state.apply(&event);
        let envelope = EventEnvelope {
            seq: inner.seq,
            at: now_ms(),
            event,
        };
        let line = serde_json::to_string(&envelope).expect("events serialize");
        if envelope.event.is_durable() {
            inner.updated_at = envelope.at;
            if let Err(e) = journal.append_line(&line) {
                tracing::error!("cannot write the journal: {e:#}");
            }
            let large = journal.len() >= COMPACT_JOURNAL_BYTES;
            let worth_rewriting = journal.len() >= journal.compacted_len().saturating_mul(2);
            if large && worth_rewriting && inner.state.status() == SessionStatus::Idle {
                let events = compact_events(&inner.state, inner.seq, envelope.at);
                if let Err(e) = journal.rewrite(&events) {
                    tracing::error!("cannot compact the journal: {e:#}");
                }
            }
            self.index_dirty.notify_one();
        }
        inner.outboxes.retain(|o| o.strong_count() > 0);
        if !inner.outboxes.is_empty() {
            let method = notification::EVENT;
            let line: Arc<str> = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{line}}}"#).into();
            for outbox in inner.outboxes.iter().filter_map(Weak::upgrade) {
                outbox.event(line.clone());
            }
        }
        if inner
            .tap
            .as_ref()
            .is_some_and(|tap| tap.send(Arc::new(envelope)).is_err())
        {
            inner.tap = None;
        }
        let status = inner.state.status();
        self.status
            .send_if_modified(|current| std::mem::replace(current, status) != status);
        true
    }

    fn snapshot_of(inner: &Inner) -> Snapshot {
        Snapshot {
            seq: inner.seq,
            status: inner.state.status(),
            state: inner.state.clone(),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Self::snapshot_of(&self.inner.lock().unwrap())
    }

    pub fn subscribe(&self, outbox: &Arc<Outbox>, reply: impl FnOnce(Snapshot) -> String) {
        let inner = &mut *self.inner.lock().unwrap();
        outbox.subscribe(reply(Self::snapshot_of(inner)));
        if !inner
            .outboxes
            .iter()
            .any(|o| std::ptr::eq(o.as_ptr(), Arc::as_ptr(outbox)))
        {
            inner.outboxes.push(Arc::downgrade(outbox));
        }
    }

    pub fn tap(&self) -> Option<mpsc::UnboundedReceiver<Arc<EventEnvelope>>> {
        let inner = &mut *self.inner.lock().unwrap();
        if inner.tap.is_some() {
            return None;
        }
        let (tap, events) = mpsc::unbounded_channel();
        inner.tap = Some(tap);
        Some(events)
    }

    pub async fn idle(&self) {
        let mut status = self.status.subscribe();
        let _ = status.wait_for(|s| *s == SessionStatus::Idle).await;
    }

    pub fn summary(&self) -> SessionSummary {
        let inner = self.inner.lock().unwrap();
        SessionSummary {
            meta: inner.state.meta.clone(),
            status: inner.state.status(),
            updated_at: inner.updated_at,
            message_count: inner.state.messages.len() as u64,
        }
    }

    pub fn freeze(&self) {
        let inner = &mut *self.inner.lock().unwrap();
        inner.journal = None;
        let closed = Message::Notification {
            method: notification::CLOSED.into(),
            params: json!({}),
        }
        .to_line();
        for outbox in inner
            .outboxes
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|o| o.is_subscribed())
        {
            outbox.reply(closed.clone());
        }
    }
}

enum Line {
    Reply(String),
    Event(Arc<str>),
}

#[derive(Default)]
struct Queue {
    lines: VecDeque<Line>,
    events: usize,
    event_bytes: usize,
    subscribed: bool,
    closed: bool,
}

#[derive(Default)]
pub struct Outbox {
    queue: Mutex<Queue>,
    ready: Notify,
}

impl Outbox {
    pub fn reply(&self, line: String) {
        self.queue.lock().unwrap().lines.push_back(Line::Reply(line));
        self.ready.notify_one();
    }

    fn subscribe(&self, reply: String) {
        self.queue.lock().unwrap().subscribed = true;
        self.reply(reply);
    }

    pub fn unsubscribe(&self) {
        self.queue.lock().unwrap().subscribed = false;
    }

    pub fn is_subscribed(&self) -> bool {
        self.queue.lock().unwrap().subscribed
    }

    fn event(&self, line: Arc<str>) {
        let queue = &mut *self.queue.lock().unwrap();
        if !queue.subscribed {
            return;
        }
        if queue.events >= MAX_QUEUED_EVENTS || queue.event_bytes + line.len() > MAX_QUEUED_BYTES {
            queue.lines.retain(|l| matches!(l, Line::Reply(_)));
            (queue.events, queue.event_bytes, queue.subscribed) = (0, 0, false);
            let lagged = Message::Notification {
                method: notification::LAGGED.into(),
                params: json!({}),
            };
            queue.lines.push_back(Line::Reply(lagged.to_line()));
        } else {
            queue.events += 1;
            queue.event_bytes += line.len();
            queue.lines.push_back(Line::Event(line));
        }
        self.ready.notify_one();
    }

    pub fn close(&self) {
        self.queue.lock().unwrap().closed = true;
        self.ready.notify_one();
    }

    pub async fn next(&self) -> Option<String> {
        loop {
            {
                let queue = &mut *self.queue.lock().unwrap();
                match queue.lines.pop_front() {
                    Some(Line::Reply(line)) => return Some(line),
                    Some(Line::Event(line)) => {
                        queue.events -= 1;
                        queue.event_bytes -= line.len();
                        return Some(line.to_string());
                    }
                    None if queue.closed => return None,
                    None => {}
                }
            }
            self.ready.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rholet_protocol::{Notice, NoticeLevel, SessionMeta, TurnOutcome};

    fn hub(dir: &std::path::Path) -> Hub {
        let meta = SessionMeta {
            id: "s".into(),
            cwd: "/".into(),
            created_at: 0,
            title: None,
            model: None,
            parent: None,
            depth: 0,
        };
        let first = EventEnvelope {
            seq: 1,
            at: 0,
            event: Event::SessionCreated { meta: meta.clone() },
        };
        Hub::new(
            SessionState::new(meta),
            Journal::open(&dir.join("j")).unwrap().0,
            &first,
        )
    }

    fn notice(text: &str) -> Event {
        Event::Notice {
            notice: Notice {
                id: "n".into(),
                level: NoticeLevel::Info,
                source: "t".into(),
                text: text.into(),
                created_at: 0,
            },
        }
    }

    #[tokio::test]
    async fn a_slow_client_is_told_it_lagged_while_a_fast_one_sees_everything() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        let (slow, fast) = (Arc::new(Outbox::default()), Arc::new(Outbox::default()));
        for outbox in [&slow, &fast] {
            hub.subscribe(outbox, |s| format!("snapshot {}", s.seq));
            assert_eq!(outbox.next().await.unwrap(), "snapshot 1");
        }
        for i in 0..=MAX_QUEUED_EVENTS {
            hub.commit(notice(&i.to_string()));
            assert!(fast.next().await.unwrap().contains(&format!("\"text\":\"{i}\"")));
        }
        assert_eq!(
            slow.next().await.unwrap(),
            r#"{"jsonrpc":"2.0","method":"events.lagged","params":{}}"#
        );
        hub.commit(notice("later"));
        hub.subscribe(&slow, |s| format!("snapshot {}", s.seq));
        assert_eq!(
            slow.next().await.unwrap(),
            format!("snapshot {}", MAX_QUEUED_EVENTS + 3)
        );
    }

    #[test]
    fn an_idle_large_journal_is_compacted_without_changing_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        let hub = hub(dir.path());
        for i in 0..100 {
            hub.commit(Event::SessionUpdated {
                title: Some(format!("title {i}")),
                model: None,
            });
        }
        hub.commit(Event::TurnStarted { turn_id: "t".into() });
        hub.commit(Event::TurnFinished {
            turn_id: "t".into(),
            outcome: TurnOutcome::Completed,
        });

        assert!(std::fs::metadata(&path).unwrap().len() < COMPACT_JOURNAL_BYTES);
        let text = std::fs::read_to_string(&path).unwrap();
        let lines = text.lines().count();
        assert!(lines < 20, "the journal still has {lines} lines");
        let (_, events) = Journal::open(&path).unwrap();
        assert_eq!(rholet_store::journal::fold(&events), Some(hub.snapshot().state));
    }

    #[test]
    fn a_frozen_hub_ignores_events() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        hub.commit(notice("a"));
        hub.freeze();
        hub.commit(notice("b"));
        assert_eq!(hub.snapshot().state.notices.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("j"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
