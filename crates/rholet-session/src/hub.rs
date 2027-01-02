use rholet_protocol::{
    Block, Event, EventCursor, EventEnvelope, HistoryPage, Message, MessageId, Notice, NoticeId, NoticeLevel,
    SessionState, SessionStatus, SessionSummary, Snapshot,
    method::{EventsPage, notification},
    now_ms,
};
use rholet_store::{Journal, journal::compact_events};
use serde_json::json;
use std::{
    collections::{HashSet, VecDeque},
    mem,
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::{Notify, mpsc, watch};

const MAX_QUEUED_EVENTS: usize = 4096;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
#[cfg(not(test))]
const SNAPSHOT_BUDGET: usize = 8 * 1024 * 1024;
#[cfg(test)]
const SNAPSHOT_BUDGET: usize = 64 * 1024;
#[cfg(not(test))]
const HISTORY_BUDGET: usize = 8 * 1024 * 1024;
#[cfg(test)]
const HISTORY_BUDGET: usize = 16 * 1024;
const HISTORY_LIMIT: usize = 100;
#[cfg(not(test))]
const COMPACT_JOURNAL_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(test)]
const COMPACT_JOURNAL_BYTES: u64 = 1024;

pub struct Hub {
    inner: Mutex<Inner>,
    status: watch::Sender<SessionStatus>,
    pub index_dirty: Notify,
    changed: watch::Sender<u64>,
    journal_path: PathBuf,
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
        let journal_path = journal.path().to_owned();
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
            changed: watch::Sender::new(0),
            journal_path,
        }
    }

    pub fn read<T>(&self, f: impl FnOnce(&SessionState) -> T) -> T {
        f(&self.inner.lock().unwrap().state)
    }

    /// Commits an event only after its durable form is in the journal. A failed durable write
    /// poisons this process instead of letting memory and the journal diverge silently; restarting
    /// the process restores the last state that was actually written.
    pub fn commit(&self, event: Event) -> Result<bool, String> {
        self.commit_if(|_| Some(event))
    }

    pub fn commit_if(&self, decide: impl FnOnce(&SessionState) -> Option<Event>) -> Result<bool, String> {
        let inner = &mut *self.inner.lock().unwrap();
        if inner.journal.is_none() {
            return Ok(false);
        }
        let Some(event) = decide(&inner.state) else {
            return Ok(false);
        };
        if let Some(error) = inner.state.persistence_error.clone() {
            return Err(format!("the session journal is unusable: {error}"));
        }
        inner.seq += 1;
        let envelope = EventEnvelope {
            seq: inner.seq,
            at: now_ms(),
            event,
        };
        let line = serde_json::to_string(&envelope).expect("events serialize");
        if envelope.event.is_durable() {
            let appended = {
                let journal = inner.journal.as_mut().expect("checked above");
                journal.append_line(&line)
            };
            if let Err(e) = appended {
                let error = format!("the journal could not be written: {e:#}");
                let failure = EventEnvelope {
                    seq: envelope.seq,
                    at: envelope.at,
                    event: Event::PersistenceFailed { error: error.clone() },
                };
                inner.state.apply(&failure.event);
                self.publish(inner, &failure, None);
                self.index_dirty.notify_one();
                return Err(error);
            }
            inner.updated_at = envelope.at;
            inner.state.apply(&envelope.event);
            self.publish(inner, &envelope, Some(&line));
            let (large, worth_rewriting) = {
                let journal = inner.journal.as_mut().expect("checked above");
                (
                    journal.len() >= COMPACT_JOURNAL_BYTES,
                    journal.len() >= journal.compacted_len().saturating_mul(2),
                )
            };
            if large && worth_rewriting && inner.state.status() == SessionStatus::Idle {
                let events = compact_events(&inner.state, inner.seq, envelope.at);
                if let Some(journal) = inner.journal.as_mut() {
                    let generation = journal.generation() + 1;
                    if let Err(e) = journal.rewrite(&events, generation) {
                        tracing::error!("cannot compact the journal: {e:#}");
                    }
                }
            }
            self.index_dirty.notify_one();
        } else {
            inner.state.apply(&envelope.event);
            self.publish(inner, &envelope, None);
        }
        Ok(true)
    }

    pub fn notify(&self, source: &str, level: NoticeLevel, text: impl Into<String>) {
        let notice = Notice {
            id: NoticeId::generate(),
            level,
            source: source.into(),
            text: text.into(),
            created_at: now_ms(),
        };
        if let Err(error) = self.commit(Event::Notice { notice }) {
            tracing::debug!("cannot record a notice: {error}");
        }
    }

    fn publish(&self, inner: &mut Inner, envelope: &EventEnvelope, serialized: Option<&str>) {
        inner.outboxes.retain(|o| o.strong_count() > 0);
        if !inner.outboxes.is_empty() {
            let serialized_once;
            let line = match serialized {
                Some(line) => line,
                None => {
                    serialized_once = serde_json::to_string(envelope).expect("events serialize");
                    &serialized_once
                }
            };
            let method = notification::EVENT;
            let line: Arc<str> = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{line}}}"#).into();
            for outbox in inner.outboxes.iter().filter_map(Weak::upgrade) {
                outbox.event(line.clone());
            }
        }
        if inner
            .tap
            .as_ref()
            .is_some_and(|tap| tap.send(Arc::new(envelope.clone())).is_err())
        {
            inner.tap = None;
        }
        let status = inner.state.status();
        self.status
            .send_if_modified(|current| mem::replace(current, status) != status);
        self.changed.send_modify(|version| *version += 1);
    }

    fn snapshot_of(inner: &Inner) -> Snapshot {
        let mut state = inner.state.clone();
        let original = state.messages.len();
        if original > 1 {
            let mut empty = state.clone();
            empty.messages.clear();
            empty.tools.clear();
            let mut used = serde_json::to_vec(&empty).map_or(0, |v| v.len()) + 64 * 1024;
            let mut referenced = HashSet::new();
            for run in state.tools.iter().filter(|run| !run.status.is_finished()) {
                used += serde_json::to_vec(run).map_or(0, |v| v.len());
                referenced.insert(run.call_id.clone());
            }
            let mut start = original;
            for message in state.messages.iter().rev() {
                let mut cost = serde_json::to_vec(message).map_or(0, |v| v.len());
                let mut message_references = HashSet::new();
                for block in &message.blocks {
                    if let Block::ToolCall { id, .. } = block
                        && !referenced.contains(id)
                        && message_references.insert(id.clone())
                        && let Some(run) = state.tools.iter().find(|run| run.call_id == *id)
                    {
                        cost += serde_json::to_vec(run).map_or(0, |v| v.len());
                    }
                }
                if start < original && used + cost > SNAPSHOT_BUDGET {
                    break;
                }
                used += cost;
                start -= 1;
                referenced.extend(message_references);
            }
            state.messages.drain(..start);
            state
                .tools
                .retain(|run| !run.status.is_finished() || referenced.contains(&run.call_id));
        }
        let has_history = state.messages.len() < inner.state.messages.len();
        Snapshot {
            seq: inner.seq,
            status: inner.state.status(),
            history_before: has_history
                .then(|| state.messages.first().map(|m| m.id.clone()))
                .flatten(),
            has_history,
            state,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Self::snapshot_of(&self.inner.lock().unwrap())
    }

    /// Durable events after a cursor, replayed from the journal. Streaming deltas and other
    /// volatile events are intentionally absent; state transitions are the resynchronization primitive.
    pub fn events_after(
        &self,
        after: Option<EventCursor>,
        limit: Option<usize>,
    ) -> Result<EventsPage, String> {
        let limit = limit.unwrap_or(100).clamp(1, 1000);
        let (events, has_more, generation, cursor_reset) =
            Journal::events_after(&self.journal_path, after, limit, HISTORY_BUDGET)
                .map_err(|e| format!("cannot read the session journal: {e:#}"))?;
        let sequence = events.last().map_or_else(
            || {
                after
                    .filter(|_| !cursor_reset)
                    .map_or(0, |cursor| cursor.sequence)
            },
            |event| event.seq,
        );
        Ok(EventsPage {
            events,
            has_more,
            next_after: EventCursor::new(generation, sequence),
            cursor_reset,
        })
    }

    pub fn history(&self, before: Option<&MessageId>, limit: Option<usize>) -> Option<HistoryPage> {
        let state = &self.inner.lock().unwrap().state;
        let end = match before {
            None => state.messages.len(),
            Some(id) => state.messages.iter().position(|m| &m.id == id)?,
        };
        let limit = limit.unwrap_or(HISTORY_LIMIT).clamp(1, HISTORY_LIMIT);
        let mut start = end;
        let mut bytes = 64 * 1024;
        let mut accounted = HashSet::new();
        while start > 0 && end - start < limit {
            let message = &state.messages[start - 1];
            let mut cost = serde_json::to_vec(message).map_or(0, |v| v.len());
            for block in &message.blocks {
                if let Block::ToolCall { id, .. } = block
                    && accounted.insert(id.clone())
                    && let Some(run) = state.tools.iter().find(|run| run.call_id == *id)
                {
                    cost += serde_json::to_vec(run).map_or(0, |v| v.len());
                }
            }
            if start < end && bytes + cost > HISTORY_BUDGET {
                break;
            }
            bytes += cost;
            start -= 1;
        }
        let messages = state.messages[start..end].to_vec();
        let mut wanted = HashSet::new();
        for message in &messages {
            for block in &message.blocks {
                if let Block::ToolCall { id, .. } = block {
                    wanted.insert(id.clone());
                }
            }
        }
        let tools = state
            .tools
            .iter()
            .filter(|run| wanted.contains(&run.call_id))
            .cloned()
            .collect();
        let has_more = start > 0;
        Some(HistoryPage {
            next_before: has_more.then(|| messages.first().map(|m| m.id.clone())).flatten(),
            messages,
            tools,
            has_more,
        })
    }

    pub async fn wait_for<T>(&self, mut decide: impl FnMut(&SessionState) -> Option<T>) -> T {
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(value) = self.read(&mut decide) {
                return value;
            }
            if changed.changed().await.is_err() {
                panic!("the session hub closed while waiting");
            }
        }
    }

    pub fn subscribe(&self, outbox: &Arc<Outbox>, reply: impl FnOnce(Snapshot) -> String) {
        let inner = &mut *self.inner.lock().unwrap();
        outbox.subscribe(reply(Self::snapshot_of(inner)));
        if !inner
            .outboxes
            .iter()
            .any(|o| ptr::eq(o.as_ptr(), Arc::as_ptr(outbox)))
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

    pub fn summary(&self) -> SessionSummary {
        let inner = self.inner.lock().unwrap();
        SessionSummary {
            meta: inner.state.meta.clone(),
            status: inner.state.status(),
            updated_at: inner.updated_at,
            message_count: inner.state.messages.len() as u64,
            persistence_error: inner.state.persistence_error.clone(),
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

pub struct Outbox {
    queue: Mutex<Queue>,
    ready: Notify,
    max_event_bytes: Arc<AtomicUsize>,
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new(Arc::new(AtomicUsize::new(MAX_QUEUED_BYTES)))
    }
}

impl Outbox {
    pub fn new(max_event_bytes: Arc<AtomicUsize>) -> Self {
        Self {
            queue: Default::default(),
            ready: Default::default(),
            max_event_bytes,
        }
    }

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
        if queue.events >= MAX_QUEUED_EVENTS
            || queue.event_bytes.saturating_add(line.len()) > self.max_event_bytes.load(Ordering::Relaxed)
        {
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
    use super::{COMPACT_JOURNAL_BYTES, Hub, MAX_QUEUED_EVENTS, Outbox, SNAPSHOT_BUDGET};
    use rholet_protocol::{
        Block, CallId, ChatMessage, Event, EventCursor, EventEnvelope, MessageId, Notice, NoticeLevel, Role,
        SessionMeta, SessionState, ToolRun, ToolStatus, TurnOutcome,
    };
    use rholet_store::{Journal, journal};
    use serde_json::json;
    use std::{
        collections::HashSet,
        fs,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    fn hub(dir: &Path) -> Hub {
        let meta = SessionMeta {
            id: "s".into(),
            cwd: "/".into(),
            created_at: 0,
            title: None,
            model: None,
            effort: None,
            model_from_config: None,
            effort_from_config: None,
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
            hub.commit(notice(&i.to_string())).unwrap();
            assert!(fast.next().await.unwrap().contains(&format!("\"text\":\"{i}\"")));
        }
        assert_eq!(
            slow.next().await.unwrap(),
            r#"{"jsonrpc":"2.0","method":"events.lagged","params":{}}"#
        );
        hub.commit(notice("later")).unwrap();
        hub.subscribe(&slow, |s| format!("snapshot {}", s.seq));
        assert_eq!(
            slow.next().await.unwrap(),
            format!("snapshot {}", MAX_QUEUED_EVENTS + 3)
        );
    }

    #[tokio::test]
    async fn changing_the_byte_limit_affects_an_existing_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        let max_event_bytes = Arc::new(AtomicUsize::new(usize::MAX));
        let outbox = Arc::new(Outbox::new(max_event_bytes.clone()));
        hub.subscribe(&outbox, |_| "snapshot".into());
        assert_eq!(outbox.next().await.unwrap(), "snapshot");

        max_event_bytes.store(1, Ordering::Relaxed);
        hub.commit(notice("x")).unwrap();
        assert_eq!(
            outbox.next().await.unwrap(),
            r#"{"jsonrpc":"2.0","method":"events.lagged","params":{}}"#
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
                effort: None,
                model_from_config: None,
                effort_from_config: None,
                clear_model: false,
                clear_effort: false,
            })
            .unwrap();
        }
        hub.commit(Event::TurnStarted { turn_id: "t".into() }).unwrap();
        hub.commit(Event::TurnFinished {
            turn_id: "t".into(),
            outcome: TurnOutcome::Completed,
        })
        .unwrap();

        assert!(fs::metadata(&path).unwrap().len() < COMPACT_JOURNAL_BYTES);
        let text = fs::read_to_string(&path).unwrap();
        let lines = text.lines().count();
        assert!(lines < 20, "the journal still has {lines} lines");
        let (journal, events) = Journal::open(&path).unwrap();
        assert!(journal.generation() >= 1);
        assert_eq!(journal::fold(&events), Some(hub.snapshot().state));

        let replay = hub.events_after(Some(EventCursor::new(0, 1)), Some(2)).unwrap();
        assert!(replay.cursor_reset);
        assert!(matches!(replay.events[0].event, Event::SessionCreated { .. }));
        assert_eq!(replay.next_after.generation, journal.generation());
        let continuation = hub.events_after(Some(replay.next_after), Some(20)).unwrap();
        assert!(!continuation.cursor_reset);
    }

    #[test]
    fn a_snapshot_omits_tool_outputs_whose_messages_crossed_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        for i in 0..10 {
            let call_id = CallId(format!("c{i}"));
            hub.commit(Event::MessageFinished {
                message: ChatMessage {
                    id: MessageId(format!("m{i}")),
                    role: Role::Assistant,
                    blocks: vec![Block::ToolCall {
                        id: call_id.clone(),
                        name: "read".into(),
                        input: json!({}),
                    }],
                    created_at: i,
                    prompt_id: None,
                    turn_id: None,
                    model: None,
                    usage: None,
                    stop_reason: None,
                },
            })
            .unwrap();
            hub.commit(Event::ToolStarted {
                run: ToolRun {
                    call_id,
                    name: "read".into(),
                    input: json!({}),
                    title: "read".into(),
                    status: ToolStatus::Completed,
                    output: String::new(),
                    content: vec![Block::Text {
                        text: "x".repeat(10_000),
                    }],
                },
            })
            .unwrap();
        }

        let snapshot = hub.snapshot();
        let referenced: HashSet<_> = snapshot
            .state
            .messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                Block::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert!(
            snapshot
                .state
                .tools
                .iter()
                .all(|run| referenced.contains(&run.call_id)),
            "snapshot keeps an unreferenced tool output"
        );
    }

    #[test]
    fn snapshots_are_bounded_and_history_pages_rewind_without_gaps_or_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        let mut ids = Vec::new();
        for i in 0..48 {
            let id = MessageId(format!("m{i}"));
            ids.push(id.clone());
            hub.commit(Event::MessageFinished {
                message: ChatMessage {
                    id,
                    role: Role::User,
                    blocks: vec![Block::Text {
                        text: format!("{i}:{}", "x".repeat(2048)),
                    }],
                    created_at: i as u64,
                    prompt_id: None,
                    turn_id: None,
                    model: None,
                    usage: None,
                    stop_reason: None,
                },
            })
            .unwrap();
        }

        let snapshot = hub.snapshot();
        assert!(snapshot.has_history);
        assert!(snapshot.state.messages.len() < ids.len());
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < SNAPSHOT_BUDGET + 64 * 1024);

        let mut pages = Vec::new();
        let mut before = snapshot.history_before.clone();
        let mut has_more = snapshot.has_history;
        while has_more {
            let page = hub.history(before.as_ref(), None).unwrap();
            has_more = page.has_more;
            before = page.next_before.clone();
            pages.splice(0..0, page.messages);
        }
        let ids_of = |messages: &[ChatMessage]| messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        let mut rewound = ids_of(&pages);
        rewound.extend(ids_of(&snapshot.state.messages));
        assert_eq!(rewound, ids);
        assert!(hub.history(Some(&MessageId("missing".into())), None).is_none());
    }

    #[test]
    fn a_frozen_hub_ignores_events() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(dir.path());
        hub.commit(notice("a")).unwrap();
        hub.freeze();
        hub.commit(notice("b")).unwrap();
        assert_eq!(hub.snapshot().state.notices.len(), 1);
        assert_eq!(
            fs::read_to_string(dir.path().join("j")).unwrap().lines().count(),
            1
        );
    }
}
