use anyhow::{Context, Result};
use rholet_protocol::{Event, EventEnvelope, SessionState, SessionSummary};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub struct Journal {
    file: File,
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
        Ok((Self { file }, parse(&text[..complete], path)?))
    }

    pub fn append(&mut self, event: &EventEnvelope) -> Result<()> {
        self.append_line(&serde_json::to_string(event)?)
    }

    pub fn append_line(&mut self, line: &str) -> Result<()> {
        Ok(self.file.write_all(
            format!(
                "{line}
"
            )
            .as_bytes(),
        )?)
    }
}

fn parse(text: &[u8], path: &Path) -> Result<Vec<EventEnvelope>> {
    text.split(|b| *b == b'\n')
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .map(|(i, line)| {
            serde_json::from_slice(line)
                .with_context(|| format!("{}:{} is not a journal entry", path.display(), i + 1))
        })
        .collect()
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

pub fn summarize(path: &Path) -> Result<Option<SessionSummary>> {
    let text = std::fs::read(path)?;
    let complete = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let events = parse(&text[..complete], path)?;
    Ok(fold(&events).map(|state| SessionSummary {
        status: rholet_protocol::SessionStatus::Stopped,
        updated_at: events.last().map_or(0, |e| e.at),
        message_count: state.messages.len() as u64,
        meta: state.meta,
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
}
