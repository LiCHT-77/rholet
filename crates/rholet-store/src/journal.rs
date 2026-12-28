use anyhow::{Context, Result};
use rholet_protocol::{Event, EventCursor, EventEnvelope, SessionState, SessionSummary};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub struct Journal {
    file: File,
    path: PathBuf,
    len: u64,
    compacted_len: u64,
    generation: u64,
}

impl Journal {
    pub fn open(path: &Path) -> Result<(Self, Vec<EventEnvelope>)> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        let complete = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if complete < text.len() {
            file.set_len(complete as u64)?;
        }
        let (generation, events) = parse_with_generation(&text[..complete], path)?;
        Ok((
            Self {
                file,
                path: path.to_owned(),
                len: complete as u64,
                compacted_len: 0,
                generation,
            },
            events,
        ))
    }

    pub fn append(&mut self, event: &EventEnvelope) -> Result<()> {
        self.append_line(&serde_json::to_string(event)?)
    }

    pub fn append_line(&mut self, line: &str) -> Result<()> {
        let line = format!("{line}\n");
        self.file.write_all(line.as_bytes())?;
        self.len += line.len() as u64;
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn compacted_len(&self) -> u64 {
        self.compacted_len
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reads complete durable journal entries above a sequence cursor. Volatile events never enter
    /// the journal, so sequence gaps in the result are normal.
    pub fn events_after(
        path: &Path,
        after: Option<EventCursor>,
        limit: usize,
        byte_budget: usize,
    ) -> Result<(Vec<EventEnvelope>, bool, u64, bool)> {
        let mut file = File::open(path)?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        let complete = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let generation = text[..complete]
            .split(|b| *b == b'\n')
            .find(|line| !line.is_empty())
            .and_then(generation_header)
            .unwrap_or(0);
        let cursor_reset = after.is_some_and(|cursor| cursor.generation != generation);
        let after_sequence = match after {
            Some(cursor) if !cursor_reset => cursor.sequence,
            _ => 0,
        };
        let mut events = Vec::new();
        let mut bytes = 1024;
        let mut has_more = false;
        for line in text[..complete]
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            if generation_header(line).is_some() {
                continue;
            }
            let envelope: EventEnvelope = serde_json::from_slice(line)
                .with_context(|| format!("{} is not a journal entry", path.display()))?;
            if envelope.seq <= after_sequence {
                continue;
            }
            let cost = line.len() + 1;
            if !events.is_empty() && (events.len() >= limit || bytes + cost > byte_budget) {
                has_more = true;
                break;
            }
            if events.len() >= limit {
                has_more = true;
                break;
            }
            bytes += cost;
            events.push(envelope);
        }
        Ok((events, has_more, generation, cursor_reset))
    }

    pub fn rewrite(&mut self, events: &[EventEnvelope], generation: u64) -> Result<()> {
        let temp = self.path.with_extension("compact");
        let result = (|| {
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(&temp)
                .with_context(|| format!("cannot open {}", temp.display()))?;
            file.set_len(0)?;
            let header = format!("{{\"journal_generation\":{generation}}}\n");
            file.write_all(header.as_bytes())?;
            let mut len = header.len() as u64;
            for event in events {
                let line = format!("{}\n", serde_json::to_string(event)?);
                file.write_all(line.as_bytes())?;
                len += line.len() as u64;
            }
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)
                .with_context(|| format!("cannot replace {}", self.path.display()))?;
            if let Some(parent) = self.path.parent()
                && let Ok(dir) = File::open(parent)
            {
                let _ = dir.sync_all();
            }
            self.file = file;
            self.len = len;
            self.compacted_len = len;
            self.generation = generation;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

fn generation_header(line: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(line)
        .ok()?
        .get("journal_generation")?
        .as_u64()
}

fn parse_with_generation(text: &[u8], path: &Path) -> Result<(u64, Vec<EventEnvelope>)> {
    let mut generation = 0;
    let mut first = true;
    let mut events = Vec::new();
    for (i, line) in text.split(|b| *b == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        if first {
            first = false;
            if let Some(found) = generation_header(line) {
                generation = found;
                continue;
            }
        }
        events.push(
            serde_json::from_slice(line)
                .with_context(|| format!("{}:{} is not a journal entry", path.display(), i + 1))?,
        );
    }
    Ok((generation, events))
}

fn parse(text: &[u8], path: &Path) -> Result<Vec<EventEnvelope>> {
    parse_with_generation(text, path).map(|(_, events)| events)
}

pub fn fold(events: &[EventEnvelope]) -> Option<SessionState> {
    let Event::SessionCreated { meta } = &events.first()?.event else {
        return None;
    };
    let mut state = SessionState::new(meta.clone());
    for envelope in events {
        state.apply(&envelope.event);
    }
    Some(state)
}

/// Events that rebuild the current state without keeping superseded history. Plugin runtime
/// state is deliberately absent: `plugin.updated` is not durable and plugins are loaded again
/// when the session process starts.
pub fn compact_events(state: &SessionState, seq: u64, at: u64) -> Vec<EventEnvelope> {
    let mut events = vec![Event::SessionCreated {
        meta: state.meta.clone(),
    }];
    events.extend(
        state
            .messages
            .iter()
            .cloned()
            .map(|message| Event::MessageFinished { message }),
    );
    events.extend(state.tools.iter().cloned().map(|run| Event::ToolStarted { run }));
    events.extend(
        state
            .execs
            .iter()
            .cloned()
            .map(|exec| Event::ExecStarted { exec }),
    );
    events.extend(
        state
            .approvals
            .iter()
            .cloned()
            .map(|approval| Event::ApprovalRequested { approval }),
    );
    events.extend(
        state
            .queue
            .iter()
            .cloned()
            .map(|prompt| Event::PromptQueued { prompt }),
    );
    for (plugin, values) in &state.plugin_state {
        for (key, value) in values {
            events.push(Event::PluginStateChanged {
                plugin: plugin.clone(),
                key: key.clone(),
                value: value.clone(),
            });
        }
    }
    events.extend(
        state
            .notices
            .iter()
            .cloned()
            .map(|notice| Event::Notice { notice }),
    );
    for (turn_id, outcome) in &state.turn_outcomes {
        events.push(Event::TurnStarted {
            turn_id: turn_id.clone(),
        });
        events.push(Event::TurnFinished {
            turn_id: turn_id.clone(),
            outcome: outcome.clone(),
        });
    }
    if let Some(turn_id) = &state.turn {
        events.push(Event::TurnStarted {
            turn_id: turn_id.clone(),
        });
    }
    let first = (seq + 1).saturating_sub(events.len() as u64).max(1);
    events
        .into_iter()
        .enumerate()
        .map(|(i, event)| EventEnvelope {
            seq: first + i as u64,
            at,
            event,
        })
        .collect()
}

pub fn summarize(path: &Path) -> Result<Option<SessionSummary>> {
    let text = std::fs::read(path)?;
    let complete = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let events = parse(&text[..complete], path)?;
    Ok(fold(&events).map(|state| SessionSummary {
        status: rholet_protocol::SessionStatus::Stopped,
        updated_at: events.last().map_or(0, |e| e.at),
        message_count: state.messages.len() as u64,
        meta: state.meta,
        persistence_error: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rholet_protocol::{Event, SessionMeta};

    fn created() -> EventEnvelope {
        EventEnvelope {
            seq: 1,
            at: 5,
            event: Event::SessionCreated {
                meta: SessionMeta {
                    id: "s".into(),
                    cwd: "/w".into(),
                    created_at: 5,
                    title: None,
                    model: None,
                    effort: None,
                    model_from_config: None,
                    effort_from_config: None,
                    parent: None,
                    depth: 0,
                },
            },
        }
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_later_appends_stay_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        Journal::open(&path).unwrap().0.append(&created()).unwrap();
        let mut raw = OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(b"{\"seq\":2,\"at").unwrap();

        let (mut journal, events) = Journal::open(&path).unwrap();
        assert_eq!(events, [created()]);
        let title = EventEnvelope {
            seq: 2,
            at: 9,
            event: Event::SessionUpdated {
                title: Some("t".into()),
                model: None,
                effort: None,
                model_from_config: None,
                effort_from_config: None,
                clear_model: false,
                clear_effort: false,
            },
        };
        journal.append(&title).unwrap();

        let summary = summarize(&path).unwrap().unwrap();
        assert_eq!(
            (summary.meta.title.as_deref(), summary.updated_at),
            (Some("t"), 9)
        );
    }

    #[test]
    fn a_broken_line_in_the_middle_is_an_error_that_names_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        std::fs::write(&path, "nope\n{}\n").unwrap();
        assert!(
            Journal::open(&path)
                .err()
                .unwrap()
                .to_string()
                .ends_with("j:1 is not a journal entry")
        );
    }

    #[test]
    fn compacted_events_rebuild_the_same_state() {
        let Event::SessionCreated { meta } = created().event else {
            unreachable!()
        };
        let mut state = SessionState::new(meta);
        for event in serde_json::json!([
            {"type": "message.finished", "message": {"id": "u", "role": "user", "blocks": [{"type": "text", "text": "hi"}], "created_at": 6}},
            {"type": "message.finished", "message": {"id": "a", "role": "assistant", "blocks": [
                {"type": "tool_call", "id": "c", "name": "read", "input": {"path": "f"}}
            ], "created_at": 7, "usage": {"input_tokens": 2, "output_tokens": 1}}},
            {"type": "tool.started", "run": {"call_id": "c", "name": "read", "input": {"path": "f"}, "title": "read f", "status": "running"}},
            {"type": "tool.finished", "call_id": "c", "status": "completed", "content": [{"type": "text", "text": "body"}]},
            {"type": "approval.requested", "approval": {"id": "ap", "title": "allow", "created_at": 8}},
            {"type": "prompt.queued", "prompt": {"id": "p", "blocks": [{"type": "text", "text": "later"}]}},
            {"type": "plugin.state", "plugin": "context", "key": "compaction", "value": {"covers_until": "a", "summary": "short"}},
            {"type": "notice", "notice": {"id": "n", "level": "info", "source": "test", "text": "note", "created_at": 9}},
            {"type": "turn.started", "turn_id": "t"},
            {"type": "turn.finished", "turn_id": "t", "outcome": {"type": "completed"}},
        ])
        .as_array()
        .unwrap()
        {
            state.apply(&serde_json::from_value(event.clone()).unwrap());
        }

        let compacted = compact_events(&state, 99, 123);
        assert_eq!(compacted.last().unwrap().seq, 99);
        assert_eq!(fold(&compacted), Some(state));
    }

    #[test]
    fn rewriting_a_journal_is_atomic_to_readers_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let (mut journal, events) = Journal::open(&path).unwrap();
        journal.append(&created()).unwrap();
        for i in 0..20 {
            journal
                .append(&EventEnvelope {
                    seq: i + 2,
                    at: i,
                    event: Event::SessionUpdated {
                        title: Some(format!("title {i}")),
                        model: None,
                        effort: None,
                        model_from_config: None,
                        effort_from_config: None,
                        clear_model: false,
                        clear_effort: false,
                    },
                })
                .unwrap();
        }
        let before = journal.len();
        drop(events);
        let (_, events) = Journal::open(&path).unwrap();
        let state = fold(&events).unwrap();
        let compacted = compact_events(&state, 21, 22);
        journal.rewrite(&compacted, 1).unwrap();
        assert_eq!(journal.len(), journal.compacted_len());
        journal
            .append_line(r#"{"seq":22,"at":23,"type":"session.updated","title":"after"}"#)
            .unwrap();

        let mut state = state;
        state.meta.title = Some("after".into());
        let (_, reopened) = Journal::open(&path).unwrap();
        assert_eq!(fold(&reopened), Some(state));
        assert!(journal.len() < before);
    }
}
