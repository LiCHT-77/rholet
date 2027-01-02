use crate::text::{CopyText, MappedLine};
use ratatui::text::Line;
use rholet_protocol::MessageId;
use std::collections::HashMap;

#[derive(Clone)]
pub struct Row {
    pub line: Line<'static>,
    pub copy: Option<CopyText>,
}

impl From<MappedLine> for Row {
    fn from(mapped: MappedLine) -> Self {
        Self {
            line: mapped.line,
            copy: Some(mapped.copy),
        }
    }
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self { line, copy: None }
    }
}

#[derive(Default)]
pub struct Cache {
    pub messages: HashMap<MessageId, (u64, Vec<Row>)>,
}
