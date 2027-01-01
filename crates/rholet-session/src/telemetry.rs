use rholet_protocol::TurnId;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub type Attributes = Map<String, Value>;

#[derive(Clone)]
pub struct Telemetry {
    inner: Arc<Inner>,
}

#[cfg(not(test))]
const MAX_TELEMETRY_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(not(test))]
const COMPACT_TELEMETRY_BYTES: usize = 16 * 1024 * 1024;
#[cfg(test)]
const MAX_TELEMETRY_BYTES: u64 = 16 * 1024;
#[cfg(test)]
const COMPACT_TELEMETRY_BYTES: usize = 8 * 1024;

struct Inner {
    writer: Mutex<Option<Writer>>,
    turns: Mutex<HashMap<String, SpanContext>>,
    path: std::path::PathBuf,
}

struct Writer {
    file: File,
    len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanContext {
    pub trace_id: String,
    pub span_id: String,
}

pub struct Span {
    telemetry: Arc<Inner>,
    data: Option<SpanData>,
}

struct SpanData {
    id: String,
    trace_id: String,
    parent_id: Option<String>,
    name: String,
    started_ms: f64,
    clock: Instant,
    attributes: Attributes,
    events: Vec<SpanEvent>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpanEvent {
    pub name: String,
    pub time_ms: f64,
    pub attributes: Attributes,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorStatus {
    pub name: String,
    pub message: String,
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SpanStatus {
    Ok,
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorStatus>,
    },
}

impl Telemetry {
    pub fn open(path: &Path) -> Self {
        let writer = open_writer(path)
            .inspect_err(|e| tracing::error!("cannot open the telemetry log {}: {e:#}", path.display()))
            .ok();
        let telemetry = Self {
            inner: Arc::new(Inner {
                writer: Mutex::new(writer),
                turns: Mutex::new(HashMap::new()),
                path: path.to_owned(),
            }),
        };
        if telemetry
            .inner
            .writer
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|writer| writer.len == 0)
        {
            telemetry.write(telemetry_schema());
        }
        telemetry
    }

    pub fn start_turn(&self, turn_id: &TurnId) -> Span {
        let span = self.start_root(
            "rholet.turn",
            attrs(json!({
                "turn.id": turn_id.as_str(),
            })),
        );
        self.inner
            .turns
            .lock()
            .unwrap()
            .insert(turn_id.as_str().to_owned(), span.context());
        span
    }

    pub fn record_interrupted_turn(&self, turn_id: &TurnId, fallback_started_ms: Option<f64>) {
        let unfinished = unfinished_turn(&self.inner);
        let ended_ms = now_ms_precise();
        let started_ms = [
            fallback_started_ms,
            unfinished.as_ref().map(|turn| turn.started_ms),
        ]
        .into_iter()
        .flatten()
        .reduce(f64::min)
        .unwrap_or(ended_ms);
        let context = unfinished.map(|turn| turn.context);
        let record = json!({
            "type": "span",
            "id": context.as_ref().map_or_else(new_span_id, |context| context.span_id.clone()),
            "traceId": context.as_ref().map_or_else(new_trace_id, |context| context.trace_id.clone()),
            "name": "rholet.turn",
            "startedMs": microseconds(started_ms),
            "endedMs": microseconds(ended_ms),
            "attributes": {
                "turn.id": turn_id.as_str(),
                "outcome": "interrupted",
                "recovered": true,
            },
            "events": [],
            "links": [],
            "status": {"status": "ok"},
        });
        write_record(&self.inner, record);
    }

    pub fn end_turn(&self, turn_id: &TurnId) {
        self.inner.turns.lock().unwrap().remove(turn_id.as_str());
    }

    pub fn turn_context(&self, turn_id: &TurnId) -> Option<SpanContext> {
        self.inner.turns.lock().unwrap().get(turn_id.as_str()).cloned()
    }

    pub fn start_root(&self, name: &str, attributes: Attributes) -> Span {
        self.start(name, None, attributes)
    }

    pub fn start_child(&self, parent: Option<SpanContext>, name: &str, attributes: Attributes) -> Span {
        self.start(name, parent, attributes)
    }

    fn start(&self, name: &str, parent: Option<SpanContext>, attributes: Attributes) -> Span {
        let trace_id = parent
            .as_ref()
            .map(|parent| parent.trace_id.clone())
            .unwrap_or_else(new_trace_id);
        let id = new_span_id();
        Span {
            telemetry: self.inner.clone(),
            data: Some(SpanData {
                id,
                trace_id,
                parent_id: parent.map(|parent| parent.span_id),
                name: name.into(),
                started_ms: now_ms_precise(),
                clock: Instant::now(),
                attributes,
                events: Vec::new(),
            }),
        }
    }

    fn write(&self, record: Value) {
        write_record(&self.inner, record);
    }
}

impl Span {
    pub fn context(&self) -> SpanContext {
        let data = self.data.as_ref().expect("a live span");
        SpanContext {
            trace_id: data.trace_id.clone(),
            span_id: data.id.clone(),
        }
    }

    pub fn elapsed_ms(&self) -> f64 {
        let data = self.data.as_ref().expect("a live span");
        elapsed_ms(data)
    }

    pub fn add_event(&mut self, name: &str, attributes: Attributes) {
        let Some(data) = self.data.as_mut() else {
            return;
        };
        data.events.push(SpanEvent {
            name: name.into(),
            time_ms: elapsed_ms(data),
            attributes,
        });
    }

    pub fn record_metric(&self, kind: &str, name: &str, unit: &str, value: f64, attributes: Attributes) {
        let Some(data) = self.data.as_ref() else {
            return;
        };
        write_record(
            &self.telemetry,
            json!({
                "type": "metric",
                "kind": kind,
                "name": name,
                "unit": unit,
                "value": microseconds(value),
                "attributes": attributes,
                "timeMs": now_ms_precise(),
                "context": {
                    "traceId": data.trace_id,
                    "spanId": data.id,
                },
            }),
        );
    }

    pub fn finish(mut self, end_attributes: Attributes, status: SpanStatus) {
        if let Some(data) = self.data.take() {
            finish_span(&self.telemetry, data, end_attributes, status);
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            // The next process finds such a turn in the journal and records it as interrupted.
            let unfinished_turn = self
                .telemetry
                .turns
                .lock()
                .unwrap()
                .values()
                .any(|turn| turn.span_id == data.id);
            if unfinished_turn {
                return;
            }
            finish_span(
                &self.telemetry,
                data,
                Attributes::new(),
                SpanStatus::Error {
                    error: Some(ErrorStatus {
                        name: "telemetry.abandoned".into(),
                        message: "the span was dropped before its outcome was recorded".into(),
                    }),
                },
            );
        }
    }
}

fn finish_span(inner: &Arc<Inner>, mut data: SpanData, end_attributes: Attributes, status: SpanStatus) {
    let ended_ms = data.started_ms + elapsed_ms(&data);
    data.attributes.extend(end_attributes);
    let mut record = json!({
        "type": "span",
        "id": data.id,
        "traceId": data.trace_id,
        "name": data.name,
        "startedMs": data.started_ms,
        "endedMs": microseconds(ended_ms),
        "attributes": data.attributes,
        "events": data.events,
        "links": [],
        "status": status,
    });
    if let Some(parent_id) = data.parent_id {
        record["parentId"] = parent_id.into();
    }
    write_record(inner, record);
}

struct UnfinishedTurn {
    context: SpanContext,
    started_ms: f64,
}

fn unfinished_turn(inner: &Inner) -> Option<UnfinishedTurn> {
    let raw = fs::read_to_string(&inner.path).ok()?;
    let mut unfinished = None;
    for line in raw.lines() {
        let Ok(span) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if span["type"] != "span" {
            continue;
        }
        if span["name"] == "rholet.turn" {
            unfinished = None;
            continue;
        }
        if !matches!(span["name"].as_str(), Some("rholet.ai.request" | "rholet.tool")) {
            continue;
        }
        let (Some(trace_id), Some(span_id), Some(started_ms)) = (
            span["traceId"].as_str(),
            span["parentId"].as_str(),
            span["startedMs"].as_f64(),
        ) else {
            continue;
        };
        let candidate = UnfinishedTurn {
            context: SpanContext {
                trace_id: trace_id.into(),
                span_id: span_id.into(),
            },
            started_ms,
        };
        if unfinished
            .as_ref()
            .is_none_or(|current: &UnfinishedTurn| started_ms < current.started_ms)
        {
            unfinished = Some(candidate);
        }
    }
    unfinished
}

fn open_writer(path: &Path) -> std::io::Result<Writer> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let mut len = file.metadata()?.len();
    let complete = complete_len(&mut file, len)?;
    if complete != len {
        file.set_len(complete)?;
        len = complete;
        tracing::warn!(
            "dropped a torn final line from the telemetry log {}",
            path.display()
        );
    }
    Ok(Writer { file, len })
}

fn complete_len(file: &mut File, len: u64) -> std::io::Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(len);
    }

    let mut end = len - 1;
    let mut chunk = [0; 8192];
    while end > 0 {
        let start = end.saturating_sub(chunk.len() as u64);
        let read = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk[..read])?;
        if let Some(newline) = chunk[..read].iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

fn write_record(inner: &Arc<Inner>, record: Value) {
    let mut slot = inner.writer.lock().unwrap();
    let Some(writer) = slot.as_mut() else {
        return;
    };
    let line = format!("{record}\n");
    if let Err(e) = writer.file.write_all(line.as_bytes()) {
        tracing::error!("cannot write the telemetry log: {e:#}");
        *slot = None;
        return;
    }
    writer.len += line.len() as u64;
    if writer.len >= MAX_TELEMETRY_BYTES
        && let Err(e) = compact(inner, writer)
    {
        tracing::error!("cannot compact the telemetry log: {e:#}");
        *slot = None;
    }
}

fn compact(inner: &Inner, writer: &mut Writer) -> std::io::Result<()> {
    let bytes = fs::read(&inner.path)?;
    let keep = bytes.len().saturating_sub(COMPACT_TELEMETRY_BYTES);
    let start = bytes[keep..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |newline| keep + newline + 1);
    let schema = format!("{}\n", telemetry_schema());
    let temp = inner.path.with_extension("compact");
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(schema.as_bytes())?;
        file.write_all(&bytes[start..])?;
        file.sync_all()?;
    }
    fs::rename(&temp, &inner.path)?;
    writer.file = OpenOptions::new().append(true).open(&inner.path)?;
    writer.len = schema.len() as u64 + (bytes.len() - start) as u64;
    if let Some(parent) = inner.path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn telemetry_schema() -> Value {
    let string = |description: &str, required: bool| json!({"type": "string", "description": description, "required": required});
    let number = |description: &str| json!({"type": "number", "description": description});
    json!({
        "type": "schema",
        "version": 1,
        "spans": {
            "rholet.ai.request": {
                "description": "One logical model request, including provider authentication and setup.",
                "startAttributes": {
                    "provider": string("Provider identifier.", true),
                    "api": string("API dialect identifier.", true),
                    "model": string("Requested model identifier without the provider prefix.", true),
                },
                "endAttributes": {
                    "stop": {
                        "type": "string",
                        "description": "Normalized stop reason.",
                        "values": ["stop", "length", "toolUse", "error", "aborted"],
                    },
                    "usage.input": number("Uncached input tokens."),
                    "usage.output": number("Output tokens."),
                    "usage.cache_read": number("Cache-read tokens."),
                    "usage.cache_write": number("Cache-write tokens."),
                    "response.id": {
                        "type": "string",
                        "description": "Provider response identifier.",
                        "cardinality": "high",
                    },
                },
                "events": {
                    "rholet.ai.first_chunk": {
                        "description": "First normalized stream event delivered.",
                        "attributes": {},
                    },
                    "rholet.ai.block": {
                        "description": "A completed content block; content is never recorded.",
                        "attributes": {
                            "type": {
                                "type": "string",
                                "description": "Block kind.",
                                "values": ["text", "thinking", "tool_call"],
                                "required": true,
                            },
                            "index": {"type": "number", "description": "Content block index.", "required": true},
                            "chars": {"type": "number", "description": "UTF-16 character count.", "required": true},
                            "tool": {"type": "string", "description": "Tool name, for tool-call blocks only."},
                        },
                    },
                },
                "status": {
                    "default": "ok",
                    "errorWhen": "The request fails: provider_error with at most 500 error-message characters. Aborted stays ok.",
                },
            },
            "rholet.turn": {
                "description": "One agent turn.",
                "startAttributes": {
                    "turn.id": {"type": "string", "description": "Turn identifier.", "required": true, "cardinality": "high"},
                },
                "endAttributes": {
                    "outcome": {
                        "type": "string",
                        "description": "Turn outcome.",
                        "values": ["completed", "cancelled", "interrupted", "incomplete", "failed"],
                    },
                    "reason": string("Machine-readable incomplete reason.", false),
                    "error": string("Bounded failure message.", false),
                    "recovered": {
                        "type": "boolean",
                        "description": "True when a restart reconstructed the interruption; timing is approximate.",
                    },
                },
                "status": {"default": "ok", "errorWhen": "The turn or its journal write fails."},
            },
            "rholet.tool": {
                "description": "One tool call, including permission checks and approval waiting.",
                "startAttributes": {
                    "tool": string("Tool name.", true),
                },
                "endAttributes": {
                    "status": {
                        "type": "string",
                        "description": "Final tool status.",
                        "values": ["completed", "failed", "denied", "cancelled", "interrupted"],
                    },
                    "output.chars": number("UTF-16 character count of textual output; output content is never recorded."),
                },
                "status": {"default": "ok", "errorWhen": "The tool fails or its journal write fails."},
            },
        },
        "metrics": {
            "rholet.ai.request.duration": {
                "kind": "histogram",
                "description": "Logical model request duration.",
                "unit": "ms",
                "attributes": {"provider": string("Provider identifier.", true), "model": string("Model identifier.", true), "stop": string("Normalized stop reason.", true)},
            },
            "rholet.ai.first_chunk.duration": {
                "kind": "histogram",
                "description": "Time to the first normalized stream event.",
                "unit": "ms",
                "attributes": {"provider": string("Provider identifier.", true), "model": string("Model identifier.", true)},
            },
            "rholet.ai.tokens": {
                "kind": "counter",
                "description": "Reported model token usage.",
                "unit": "token",
                "attributes": {
                    "provider": string("Provider identifier.", true),
                    "model": string("Model identifier.", true),
                    "kind": {"type": "string", "description": "Token usage category.", "values": ["input", "output", "cache_read", "cache_write"], "required": true},
                },
            },
        },
    })
}

fn now_ms_precise() -> f64 {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    microseconds(duration.as_secs_f64() * 1000.0)
}

fn elapsed_ms(data: &SpanData) -> f64 {
    microseconds(data.clock.elapsed().as_secs_f64() * 1000.0)
}

fn microseconds(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

fn new_trace_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_span_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
}

pub fn attrs(value: Value) -> Attributes {
    match value {
        Value::Object(attributes) => attributes,
        _ => unreachable!("telemetry attributes are objects"),
    }
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn bounded_error(message: &str) -> String {
    message.chars().take(500).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_and_metrics_are_content_free_json_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.jsonl");
        let telemetry = Telemetry::open(&path);
        let mut span = telemetry.start_root("rholet.test", attrs(json!({"key": "value"})));
        span.add_event("rholet.test.event", Attributes::new());
        let context = span.context();
        span.record_metric("counter", "rholet.test.count", "token", 3.0, Attributes::new());
        span.finish(attrs(json!({"done": true})), SpanStatus::Ok);

        let lines: Vec<Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["type"], "schema");
        let span = lines
            .iter()
            .find(|line| line["type"] == "span")
            .expect("a span is recorded");
        assert_eq!(span["traceId"], context.trace_id);
        assert_eq!(span["events"][0]["name"], "rholet.test.event");
        assert_eq!(span["attributes"]["done"], true);
        let metric = lines
            .iter()
            .find(|line| line["type"] == "metric")
            .expect("a metric is recorded");
        assert_eq!(metric["context"]["spanId"], context.span_id);
    }

    #[test]
    fn a_torn_final_line_is_dropped_when_the_log_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.jsonl");
        std::fs::write(&path, "{\"type\":\"schema\"}\n{\"type\":\"span\"").unwrap();
        let telemetry = Telemetry::open(&path);
        telemetry
            .start_root("rholet.test", Attributes::new())
            .finish(Attributes::new(), SpanStatus::Ok);

        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["type"], "span");
    }

    #[test]
    fn the_log_compacts_at_its_size_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.jsonl");
        let telemetry = Telemetry::open(&path);
        for index in 0..12 {
            let span = telemetry.start_root(
                "rholet.test",
                attrs(json!({"index": index, "padding": "x".repeat(1500)})),
            );
            span.finish(Attributes::new(), SpanStatus::Ok);
        }

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.len() < MAX_TELEMETRY_BYTES as usize + 2048);
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["type"], "schema");
        let spans = lines.iter().filter(|line| line["type"] == "span").count();
        assert!(spans < 12, "old spans were not dropped: {spans}");
        assert!(spans > 0, "compaction dropped every span");
    }
}
