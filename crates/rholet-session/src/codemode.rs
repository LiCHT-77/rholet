use crate::session;
use crate::tools;
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{Block, CallId, Event};
use rquickjs::{CatchResultExt, Context, Function, Object, Runtime, Value as JsValue, context::EvalOptions};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    any::Any,
    cell::RefCell,
    collections::HashSet,
    mem,
    panic::{self, AssertUnwindSafe},
    rc::Rc,
    sync::{
        self, Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const PRELUDE: &str = include_str!("codemode_prelude.js");
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
const STACK_SIZE: usize = 512 * 1024;
const THREAD_STACK: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
const CHARS_PER_TOKEN: usize = 4;
const WAIT_SLICE: Duration = Duration::from_millis(20);
const MAX_TIMEOUT_MS: u64 = i32::MAX as u64;
const MAX_FIELDS: usize = 12;
const ANY_OBJECT: &str = "Record<string, unknown>";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    max_output_tokens: Option<usize>,
    timeout_ms: Option<u64>,
}

#[derive(Clone)]
struct CodemodeTool {
    name: String,
    js_name: String,
    description: String,
    parameters: Value,
    parallel: bool,
}

#[derive(Clone, Debug)]
enum OutputItem {
    Text { text: String, console: bool },
    Image { data: String, mime_type: String },
}

#[derive(Clone, Debug)]
enum VmEvent {
    Output(OutputItem),
    Call {
        target: String,
        id: u32,
        name: String,
        args: Option<String>,
    },
    Done {
        ok: bool,
        payload: Option<String>,
        writes: Option<String>,
    },
}

struct ToolRequest {
    id: u32,
    name: String,
    args: Option<String>,
    reply: Sender<ToolResponse>,
}

struct ToolResponse {
    id: u32,
    result: Result<Option<String>, String>,
}

struct Done {
    ok: bool,
    payload: Option<String>,
    writes: Option<String>,
}

struct WorkerOutcome {
    done: Option<Done>,
    error: Option<String>,
    output: Vec<OutputItem>,
    wall_time: Duration,
}

fn error_text(error: impl ToString) -> String {
    error.to_string()
}

fn js_string(value: &JsValue) -> rquickjs::Result<Option<String>> {
    if value.is_undefined() {
        return Ok(None);
    }
    let Some(string) = value.as_string() else {
        return Err(rquickjs::Error::Unknown);
    };
    string.to_string().map(Some)
}

fn js_error_text(value: &JsValue) -> String {
    if let Ok(Some(text)) = js_string(value) {
        return text;
    }
    if let Some(object) = value.as_object() {
        let read = |key: &str| -> Option<String> {
            let value = object.get::<_, JsValue>(key).ok()?;
            js_string(&value).ok().flatten()
        };
        let mut text = read("name").unwrap_or_else(|| "Error".into());
        for (separator, key) in [(": ", "message"), ("\n", "stack")] {
            if let Some(part) = read(key).filter(|part| !part.trim().is_empty()) {
                text.push_str(separator);
                text.push_str(part.trim_end());
            }
        }
        return text;
    }
    "a queued job threw an exception".into()
}

fn take_string(value: &JsValue, what: &str) -> rquickjs::Result<String> {
    js_string(value)?
        .ok_or(rquickjs::Error::Unknown)
        .map_err(|error| {
            tracing::warn!("codemode bridge expected {what}: {error}");
            rquickjs::Error::Unknown
        })
}

fn install_bridge<'js>(
    ctx: &rquickjs::Ctx<'js>,
    events: Rc<RefCell<Vec<VmEvent>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |kind: String, a: JsValue, b: JsValue, c: JsValue| {
            let event = match kind.as_str() {
                "output" => {
                    let kind = take_string(&a, "an output kind")?;
                    let data = take_string(&b, "output data")?;
                    let item = match kind.as_str() {
                        "image" => OutputItem::Image {
                            data,
                            mime_type: take_string(&c, "an image type")?,
                        },
                        "console" => OutputItem::Text {
                            text: data,
                            console: true,
                        },
                        _ => OutputItem::Text {
                            text: data,
                            console: false,
                        },
                    };
                    VmEvent::Output(item)
                }
                "call" | "global" => VmEvent::Call {
                    target: kind.clone(),
                    id: a.as_number().unwrap_or_default() as u32,
                    name: take_string(&b, "a call name")?,
                    args: js_string(&c)?,
                },
                "done" => VmEvent::Done {
                    ok: a.as_bool().unwrap_or(false),
                    payload: js_string(&b)?,
                    writes: js_string(&c)?,
                },
                _ => return Err(rquickjs::Error::Unknown),
            };
            events.borrow_mut().push(event);
            Ok(())
        },
    )
}

fn identifier(name: &str) -> String {
    let mut out = String::new();
    for char in name.chars() {
        let valid = if out.is_empty() {
            char.is_ascii_alphabetic() || char == '_' || char == '$'
        } else {
            char.is_ascii_alphanumeric() || char == '_' || char == '$'
        };
        out.push(if valid { char } else { '_' });
    }
    if out.is_empty() { "_".into() } else { out }
}

fn comparable(name: &str) -> String {
    name.chars()
        .filter(|char| char.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn first_sentence(text: &str) -> &str {
    let line = text.trim_start().lines().next().unwrap_or_default();
    let end = line
        .match_indices(['.', '!', '?'])
        .map(|(index, _)| index + 1)
        .find(|&end| line[end..].starts_with(char::is_whitespace))
        .unwrap_or(line.len());
    line[..end].trim()
}

fn resolve_ref<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
    if depth > 4 {
        return schema;
    }
    let Some(reference) = schema["$ref"].as_str() else {
        return schema;
    };
    let Some(path) = reference.strip_prefix('#') else {
        return schema;
    };
    match root.pointer(path) {
        Some(found) => resolve_ref(found, root, depth + 1),
        None => schema,
    }
}

fn ts_type(schema: &Value, root: &Value, depth: usize) -> String {
    if depth > 3 {
        return "unknown".into();
    }
    let schema = resolve_ref(schema, root, 0);
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    if let Some(values) = schema["enum"].as_array() {
        return values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(" | ");
    }
    let known = |ts: &String| ts != "unknown";
    let variants = |key: &str| -> Vec<String> {
        let variants = schema[key].as_array().into_iter().flatten();
        variants
            .map(|variant| ts_type(variant, root, depth + 1))
            .collect()
    };
    let mut parts = variants("allOf");
    for union in ["anyOf", "oneOf"] {
        let variants = variants(union);
        if variants.iter().all(known) {
            parts.push(variants.join(" | "));
        }
    }
    parts.retain(|part| !part.is_empty() && known(part));
    let plain = ts_plain_type(schema, root, depth);
    if known(&plain) && (parts.is_empty() || plain != ANY_OBJECT) {
        parts.insert(0, plain);
    }
    match parts.len() {
        0 => "unknown".into(),
        1 => parts.remove(0),
        _ => parts
            .iter()
            .map(|part| ts_group(part))
            .collect::<Vec<_>>()
            .join(" & "),
    }
}

fn ts_group(ts: &str) -> String {
    if ts.contains(" | ") || ts.contains(" & ") {
        format!("({ts})")
    } else {
        ts.into()
    }
}

fn ts_plain_type(schema: &Value, root: &Value, depth: usize) -> String {
    let kind = match &schema["type"] {
        Value::Array(kinds) => {
            let kinds = kinds.iter().filter_map(Value::as_str);
            return kinds
                .map(|kind| ts_type_of_kind(kind, schema, root, depth))
                .collect::<Vec<_>>()
                .join(" | ");
        }
        Value::String(kind) => kind.as_str(),
        _ if schema["properties"].is_object() => "object",
        _ if schema["items"].is_object() => "array",
        _ => "",
    };
    ts_type_of_kind(kind, schema, root, depth)
}

fn ts_type_of_kind(kind: &str, schema: &Value, root: &Value, depth: usize) -> String {
    match kind {
        "string" | "boolean" | "null" => kind.into(),
        "number" | "integer" => "number".into(),
        "array" => format!("{}[]", ts_group(&ts_type(&schema["items"], root, depth + 1))),
        "object" => {
            let Some(properties) = schema["properties"]
                .as_object()
                .filter(|properties| !properties.is_empty())
            else {
                return ANY_OBJECT.into();
            };
            let required: HashSet<&str> = schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut room = MAX_FIELDS.saturating_sub(required.len());
            let mut omitted = Vec::new();
            let mut fields = Vec::new();
            for (name, property) in properties {
                let is_required = required.contains(name.as_str());
                if !is_required && room == 0 {
                    omitted.push(name.as_str());
                    continue;
                }
                if !is_required {
                    room -= 1;
                }
                let optional = if is_required { "" } else { "?" };
                let key = if identifier(name) == *name {
                    name.clone()
                } else {
                    json!(name).to_string()
                };
                let comment = property["description"]
                    .as_str()
                    .map(|text| format!(" /* {} */", first_sentence(text).replace("*/", "* /")))
                    .unwrap_or_default();
                fields.push(format!(
                    "{key}{optional}: {}{comment}",
                    ts_type(property, root, depth + 1)
                ));
            }
            let omitted = if omitted.is_empty() {
                String::new()
            } else {
                format!(
                    " /* also optional: {} */",
                    omitted.join(", ").replace("*/", "* /")
                )
            };
            format!("{{ {}{omitted} }}", fields.join("; "))
        }
        _ => "unknown".into(),
    }
}

fn declaration(tool: &CodemodeTool, full: bool) -> String {
    let description = if full {
        tool.description.trim()
    } else {
        first_sentence(tool.description.trim())
    };
    let input = ts_type(&tool.parameters, &tool.parameters, 0);
    format!(
        "{}{}{}(input: {}): Promise<unknown>;",
        if description.is_empty() {
            String::new()
        } else {
            format!("{description}\n\n")
        },
        if tool.js_name == tool.name {
            String::new()
        } else {
            format!("// tool name: {}\n", tool.name)
        },
        if identifier(&tool.js_name) == tool.js_name {
            format!("declare function {}", tool.js_name)
        } else {
            format!("tools[{}]", json!(tool.js_name))
        },
        input
    )
}

fn namespace_of(name: &str) -> Option<String> {
    let mut parts = name.split("__");
    match (parts.next(), parts.next()) {
        (Some("mcp"), Some(server)) if !server.is_empty() => Some(format!("mcp__{server}")),
        _ => None,
    }
}

fn search_score(query: &str, text: &str) -> usize {
    let query = query.to_lowercase();
    let text = text.to_lowercase();
    if query.is_empty() {
        return 0;
    }
    let mut score = if text.contains(&query) { 20 } else { 0 };
    for word in query.split_whitespace() {
        if text.contains(word) {
            score += 5 + word.len().min(8);
        }
    }
    score
}

fn tools_in_namespace<'a>(tools: &'a [CodemodeTool], namespace: &str) -> Vec<&'a CodemodeTool> {
    tools
        .iter()
        .filter(|tool| namespace_of(&tool.name).is_some_and(|found| found == namespace))
        .collect()
}

fn unique_namespace(tools: &[CodemodeTool], matches: impl Fn(&str) -> bool) -> Option<String> {
    let mut namespaces = HashSet::new();
    for found in tools.iter().filter_map(|tool| namespace_of(&tool.name)) {
        if matches(&found) {
            namespaces.insert(found);
        }
    }
    if namespaces.len() == 1 {
        namespaces.into_iter().next()
    } else {
        None
    }
}

fn namespace_tools<'a>(tools: &'a [CodemodeTool], namespace: &str) -> Vec<&'a CodemodeTool> {
    let exact = tools_in_namespace(tools, namespace);
    if !exact.is_empty() {
        return exact;
    }
    if namespace
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mcp__"))
    {
        let folded = namespace.to_lowercase();
        if let Some(found) = unique_namespace(tools, |name| name.to_lowercase() == folded) {
            return tools_in_namespace(tools, &found);
        }
        let wanted = comparable(namespace);
        if let Some(found) = unique_namespace(tools, |name| comparable(name) == wanted) {
            return tools_in_namespace(tools, &found);
        }
        return Vec::new();
    }
    let wanted = comparable(namespace);
    tools
        .iter()
        .filter(|tool| {
            namespace_of(&tool.name).is_some_and(|found| {
                comparable(&found) == wanted || comparable(found.trim_start_matches("mcp__")) == wanted
            })
        })
        .collect()
}

fn search_tools(tools: &[CodemodeTool], query: &str, limit: usize, namespace: Option<&str>) -> Vec<Value> {
    let selected: Vec<_> = match namespace {
        Some(namespace) => namespace_tools(tools, namespace),
        None => tools.iter().collect(),
    };
    let mut scored: Vec<_> = selected
        .into_iter()
        .map(|tool| {
            (
                search_score(query, &format!("{} {}", tool.name, tool.description)),
                tool,
            )
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|(a, left), (b, right)| b.cmp(a).then_with(|| left.name.cmp(&right.name)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, tool)| json!({"name": tool.js_name, "description": declaration(tool, false)}))
        .collect()
}

fn find_tool<'a>(tools: &'a [CodemodeTool], name: &str) -> Option<&'a CodemodeTool> {
    let exact = tools.iter().find(|tool| tool.name == name);
    if let Some(tool) = exact.or_else(|| tools.iter().find(|tool| tool.js_name == name)) {
        return Some(tool);
    }
    let wanted = comparable(name);
    let mut matches = tools
        .iter()
        .filter(|tool| comparable(&tool.name) == wanted || comparable(&tool.js_name) == wanted);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn namespace_answer(tools: &[CodemodeTool], namespace: &str) -> Option<String> {
    let found = namespace_tools(tools, namespace);
    if found.is_empty() {
        return None;
    }
    let mut lines = vec![format!("namespace {namespace}")];
    for tool in found {
        lines.push(format!(
            "- `{}`: {}",
            tool.js_name,
            first_sentence(&tool.description)
        ));
    }
    Some(lines.join("\n"))
}

fn name_answer(tools: &[CodemodeTool], name: &str) -> String {
    if let Some(tool) = find_tool(tools, name) {
        declaration(tool, true)
    } else if let Some(namespace) = namespace_answer(tools, name) {
        namespace
    } else {
        let results = search_tools(tools, name, 6, None);
        if results.is_empty() {
            format!("no tools match {name:?}")
        } else {
            results
                .iter()
                .map(|hit| {
                    format!(
                        "- `{}`: {}",
                        hit["name"].as_str().unwrap(),
                        hit["description"].as_str().unwrap()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

fn search_answer(tools: &[CodemodeTool], search: &Map<String, Value>) -> Result<String, String> {
    let query = search.get("query").and_then(Value::as_str).unwrap_or_default();
    let namespace = search.get("namespace").and_then(Value::as_str);
    let limit = search
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(6)
        .clamp(1, 20) as usize;
    if query.is_empty() && namespace.is_none() {
        return Err("an api() object needs query or namespace".into());
    }
    Ok(if query.is_empty() {
        namespace_answer(tools, namespace.unwrap_or_default())
            .unwrap_or_else(|| format!("no namespace matches {:?}", namespace.unwrap_or_default()))
    } else {
        let results = search_tools(tools, query, limit, namespace);
        if results.is_empty() {
            format!("no tools match {query:?}")
        } else {
            let mut text = Vec::new();
            for hit in results.iter().take(2) {
                if let Some(tool) = find_tool(tools, hit["name"].as_str().unwrap_or_default()) {
                    text.push(declaration(tool, false));
                }
            }
            for hit in results.iter().skip(2) {
                text.push(format!(
                    "- `{}`: {}",
                    hit["name"].as_str().unwrap(),
                    hit["description"].as_str().unwrap()
                ));
            }
            text.join("\n\n")
        }
    })
}

fn api_answer(tools: &[CodemodeTool], args: &[Value]) -> Result<Value, String> {
    let mut flat = Vec::new();
    for arg in args {
        if let Value::Array(inner) = arg {
            flat.extend(inner.iter().cloned());
        } else {
            flat.push(arg.clone());
        }
    }
    if flat.is_empty() {
        return Err("api() expects at least one namespace, tool name, or search object".into());
    }
    let mut answers = Vec::new();
    for arg in flat {
        let answer = match &arg {
            Value::String(name) => name_answer(tools, name),
            Value::Object(search) => search_answer(tools, search)?,
            _ => return Err("api() arguments must be strings or objects".into()),
        };
        answers.push(answer);
    }
    Ok(Value::String(answers.join("\n\n")))
}

fn execute_global(name: &str, args_json: Option<&str>, tools: &[CodemodeTool]) -> Result<Value, String> {
    let args: Vec<Value> = match args_json {
        Some(json) => {
            serde_json::from_str(json).map_err(|_| "the global arguments are not valid JSON".to_owned())?
        }
        None => Vec::new(),
    };
    match name {
        "api" => api_answer(tools, &args),
        "searchTools" => {
            let query = args.first().and_then(Value::as_str).unwrap_or_default();
            let options = args.get(1);
            let limit = options
                .and_then(|value| value["limit"].as_u64())
                .unwrap_or(8)
                .clamp(1, 50) as usize;
            let namespace = options.and_then(|value| value["namespace"].as_str());
            Ok(json!(search_tools(tools, query, limit, namespace)))
        }
        "describeTool" => {
            let name = args.first().and_then(Value::as_str).unwrap_or_default();
            Ok(find_tool(tools, name)
                .map(|tool| Value::String(declaration(tool, true)))
                .unwrap_or(Value::Null))
        }
        "describeNamespace" => {
            let name = args.first().and_then(Value::as_str).unwrap_or_default();
            let members: Vec<Value> = namespace_tools(tools, name)
                .into_iter()
                .map(|tool| Value::String(tool.js_name.clone()))
                .collect();
            Ok(if members.is_empty() {
                Value::Null
            } else {
                json!({"name": name, "tools": members})
            })
        }
        _ => Err(format!("Unknown global {name:?}")),
    }
}

fn split_options(script: &str) -> Result<(String, Options), String> {
    if script.trim().is_empty() {
        return Err("expected JavaScript source text".into());
    }
    if let Some((index, _)) = script
        .lines()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_start().starts_with("// @options:"))
    {
        return Err(format!(
            "a codemode options line must be the first line; found one on line {}",
            index + 1
        ));
    }
    let first_end = script.find('\n').unwrap_or(script.len());
    let first = script[..first_end].trim_end_matches('\r');
    let trimmed = first.trim_start();
    if let Some(options) = trimmed.strip_prefix("// @options:") {
        let options: Options = serde_json::from_str(options.trim())
            .map_err(|error| format!("invalid codemode options: {error}"))?;
        if options
            .timeout_ms
            .is_some_and(|timeout| timeout == 0 || timeout > MAX_TIMEOUT_MS)
        {
            return Err(format!(
                "codemode timeout_ms must be a positive integer up to {MAX_TIMEOUT_MS}"
            ));
        }
        let code = script[first_end..].to_owned();
        if code.trim().is_empty() {
            return Err("the codemode options line must be followed by JavaScript source".into());
        }
        return Ok((code, options));
    }
    Ok((
        script.to_owned(),
        Options {
            max_output_tokens: None,
            timeout_ms: None,
        },
    ))
}

fn serialize_store(store: &Value) -> Map<String, Value> {
    let mut serialized = Map::new();
    for (key, value) in store.as_object().into_iter().flatten() {
        serialized.insert(key.clone(), Value::String(value.to_string()));
    }
    serialized
}

fn content_value(content: &[Block]) -> Value {
    if let [Block::Text { text }] = content {
        return Value::String(text.clone());
    }
    Value::Array(
        content
            .iter()
            .map(|block| match block {
                Block::Text { text } => json!({"type": "text", "text": text}),
                Block::Image { media_type, data } => {
                    json!({"type": "image", "mimeType": media_type, "data": data})
                }
                Block::Thinking { text, .. } => json!({"type": "text", "text": text}),
                Block::ToolCall { name, input, .. } => {
                    json!({"type": "tool_call", "name": name, "input": input})
                }
            })
            .collect(),
    )
}

fn content_error(content: &[Block]) -> String {
    let text: Vec<_> = content
        .iter()
        .filter_map(|block| match block {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.is_empty() {
        serde_json::to_string(&content_value(content)).unwrap_or_else(|_| "the tool failed".into())
    } else {
        text.join("\n")
    }
}

fn truncate_middle(text: &mut String, max_chars: usize) {
    let total = text.chars().count();
    if total <= max_chars {
        return;
    }
    let keep = max_chars.saturating_sub(80) / 2;
    let omitted = total - 2 * keep;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(total - keep).collect();
    *text = format!("{head}\n(... {omitted} characters omitted ...)\n{tail}");
}

fn error_from_json(json: Option<&str>) -> String {
    let Some(json) = json else {
        return "the script failed".into();
    };
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return json.to_owned();
    };
    value["stack"]
        .as_str()
        .or_else(|| value["message"].as_str())
        .unwrap_or(json)
        .to_owned()
}

fn format_result(outcome: WorkerOutcome, max_output_chars: usize) -> Value {
    let returned = done_value(&outcome);
    let mut output = outcome.output;
    if let Some(value) = returned {
        output.push(OutputItem::Text {
            text: value,
            console: false,
        });
    }
    let success = outcome.error.is_none() && outcome.done.as_ref().is_some_and(|done| done.ok);
    let mut body = format!(
        "Script {} in {:.2}s",
        if success { "completed" } else { "failed" },
        outcome.wall_time.as_secs_f32()
    );
    if let Some(error) = outcome.error.as_deref() {
        body.push_str("\nScript error: ");
        body.push_str(error);
    } else if let Some(done) = &outcome.done
        && !done.ok
    {
        body.push_str("\nScript error: ");
        body.push_str(&error_from_json(done.payload.as_deref()));
    } else if outcome.done.is_none() {
        body.push_str("\nScript error: the sandbox ended before the script finished");
    }

    let texts: Vec<_> = output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Text { text, console: false } => Some(text),
            _ => None,
        })
        .collect();
    if texts.is_empty() {
        body.push_str("\n(no output)");
    } else {
        for (index, text) in texts.iter().enumerate() {
            body.push('\n');
            if texts.len() > 1 {
                body.push_str(&format!("\n==> text {}/{} <==\n", index + 1, texts.len()));
            }
            body.push_str(text);
        }
    }
    let console: Vec<_> = output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Text { text, console: true } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if !console.is_empty() {
        body.push_str("\n<console_output>\n");
        body.push_str(&console.join("\n"));
        body.push_str("\n</console_output>");
    }
    truncate_middle(&mut body, max_output_chars);
    let mut blocks = vec![Block::Text { text: body }];
    blocks.extend(output.into_iter().filter_map(|item| match item {
        OutputItem::Image { data, mime_type } => Some(Block::Image {
            media_type: mime_type,
            data,
        }),
        _ => None,
    }));
    json!({"content": blocks, "is_error": !success})
}

fn done_value(outcome: &WorkerOutcome) -> Option<String> {
    let done = outcome.done.as_ref().filter(|done| done.ok)?;
    let payload = done.payload.as_deref()?;
    let value = serde_json::from_str::<Value>(payload).ok()?;
    Some(match value {
        Value::String(text) => text,
        other => other.to_string(),
    })
}

fn apply_store_writes(session: &session::Session, plugin: &str, done: Option<&Done>) -> OpResult<()> {
    let Some(writes) = done
        .filter(|done| done.ok)
        .and_then(|done| done.writes.as_deref())
    else {
        return Ok(());
    };
    let entries: Vec<Value> = serde_json::from_str(writes).map_err(PluginError::from)?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut writes = Vec::new();
    for entry in entries {
        let pair = entry
            .as_array()
            .ok_or_else(|| PluginError::new("malformed codemode store write"))?;
        let key = pair
            .first()
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| PluginError::new("malformed codemode store key"))?
            .to_owned();
        if pair.len() == 1 {
            writes.push((key, None));
        } else {
            let json = pair.get(1).and_then(Value::as_str).unwrap_or("null");
            writes.push((key, Some(serde_json::from_str(json).map_err(PluginError::from)?)));
        }
    }
    session
        .hub
        .commit_if(|state| {
            let current = state
                .plugin_state
                .get(plugin)
                .and_then(|plugin| plugin.get("store"))
                .unwrap_or(&Value::Null);
            let mut store = current.as_object().cloned().unwrap_or_default();
            for (key, value) in writes {
                match value {
                    Some(value) => {
                        store.insert(key, value);
                    }
                    None => {
                        store.remove(&key);
                    }
                }
            }
            let value = Value::Object(store);
            (current != &value).then(|| Event::PluginStateChanged {
                plugin: plugin.into(),
                key: "store".into(),
                value,
            })
        })
        .map_err(PluginError::new)?;
    Ok(())
}

fn parse_tools(value: Value) -> Vec<CodemodeTool> {
    let mut tools: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| tool["name"] != "codemode")
        .map(|tool| {
            let name = tool["name"].as_str().unwrap_or_default().to_owned();
            CodemodeTool {
                js_name: identifier(&name),
                name,
                description: tool["description"].as_str().unwrap_or_default().to_owned(),
                parameters: tool["parameters"].clone(),
                parallel: tool["parallel"].as_bool().unwrap_or(false),
            }
        })
        .collect();
    let mut taken: HashSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    for tool in &mut tools {
        if tool.js_name != tool.name && !taken.insert(tool.js_name.clone()) {
            tool.js_name.clone_from(&tool.name);
        }
    }
    tools
}

async fn acquire_tool_gate(
    gate: Arc<RwLock<()>>,
    parallel: bool,
    cancel: &CancellationToken,
) -> Option<Box<dyn Any + Send>> {
    let acquire = async move {
        if parallel {
            Box::new(gate.read_owned().await) as Box<dyn Any + Send>
        } else {
            Box::new(gate.write_owned().await) as Box<dyn Any + Send>
        }
    };
    tokio::select! {
        guard = acquire => Some(guard),
        () = cancel.cancelled() => None,
    }
}

struct Limit {
    cancel: CancellationToken,
    deadline: Instant,
    timeout: Duration,
}

impl Limit {
    fn reached(&self) -> Option<String> {
        if self.cancel.is_cancelled() {
            Some("cancelled by the user".into())
        } else if Instant::now() >= self.deadline {
            Some(format!(
                "the script timed out after {} ms",
                self.timeout.as_millis()
            ))
        } else {
            None
        }
    }

    fn explain(&self, error: String) -> String {
        let interrupted = error.contains("interrupted");
        interrupted.then(|| self.reached()).flatten().unwrap_or(error)
    }
}

struct WorkerConfig {
    code: String,
    tools: Vec<CodemodeTool>,
    tools_json: String,
    globals_json: String,
    store_json: String,
    calls: mpsc::UnboundedSender<ToolRequest>,
    cancel: CancellationToken,
    timeout: Duration,
}

fn printed(events: &RefCell<Vec<VmEvent>>) -> Vec<OutputItem> {
    let events = events.take().into_iter();
    events
        .filter_map(|event| match event {
            VmEvent::Output(item) => Some(item),
            _ => None,
        })
        .collect()
}

/// The functions that the prelude returns to the host.
struct Prelude<'js> {
    settle: Function<'js>,
    run: Function<'js>,
    stalled: Function<'js>,
}

impl<'js> Prelude<'js> {
    fn load(
        ctx: &rquickjs::Ctx<'js>,
        events: Rc<RefCell<Vec<VmEvent>>>,
        tools_json: String,
        globals_json: String,
        store_json: String,
    ) -> Result<Self, String> {
        let bridge = install_bridge(ctx, events).map_err(error_text)?;
        let mut options = EvalOptions::default();
        options.filename = Some("codemode-prelude.js".into());
        let prelude: Function = ctx
            .eval_with_options(PRELUDE, options)
            .catch(ctx)
            .map_err(error_text)?;
        let api: Object = prelude
            .call((bridge, tools_json, globals_json, store_json, "[]"))
            .catch(ctx)
            .map_err(error_text)?;
        Ok(Self {
            settle: api.get("settle").map_err(error_text)?,
            run: api.get("run").map_err(error_text)?,
            stalled: api.get("stalled").map_err(error_text)?,
        })
    }
}

/// A script that was started and waits for the host to answer its calls.
struct RunningScript<'a, 'js> {
    ctx: &'a rquickjs::Ctx<'js>,
    prelude: Prelude<'js>,
    events: &'a RefCell<Vec<VmEvent>>,
    limit: &'a Limit,
    tools: &'a [CodemodeTool],
    calls: &'a mpsc::UnboundedSender<ToolRequest>,
    reply: Sender<ToolResponse>,
    responses: Receiver<ToolResponse>,
    pending: HashSet<u32>,
    output: Vec<OutputItem>,
    done: Option<Done>,
}

impl RunningScript<'_, '_> {
    /// Runs until the script reports its result in `done`, or fails with the error that stopped the engine.
    fn finish(&mut self) -> Result<(), String> {
        loop {
            if let Err(error) = self.ctx.drain_jobs() {
                let text = match error.into_value(self.ctx) {
                    Ok(value) => js_error_text(&value),
                    Err(_) => "a queued job threw an exception".into(),
                };
                return Err(self.limit.explain(text));
            }
            let settled_global = self.handle_events()?;
            if self.done.is_some() {
                return Ok(());
            }
            if settled_global {
                continue;
            }
            if self.pending.is_empty() {
                let stalled = self.prelude.stalled.call::<_, bool>(()).catch(self.ctx);
                if stalled.map_err(|error| self.limit.explain(error_text(error)))? {
                    continue;
                }
                return Err("the script ended without reporting its result".into());
            }
            if let Some(reason) = self.limit.reached() {
                self.limit.cancel.cancel();
                return Err(reason);
            }
            match self.responses.recv_timeout(WAIT_SLICE) {
                Ok(response) => {
                    self.pending.remove(&response.id);
                    self.settle(response.id, response.result)?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("the session stopped while tool calls were running".into());
                }
            }
        }
    }

    /// Returns whether a global was answered, which lets the script go on at once.
    fn handle_events(&mut self) -> Result<bool, String> {
        let mut settled_global = false;
        for event in mem::take(&mut *self.events.borrow_mut()) {
            match event {
                VmEvent::Output(item) => self.output.push(item),
                VmEvent::Done { ok, payload, writes } => {
                    let interrupted = !ok
                        && payload
                            .as_deref()
                            .is_some_and(|payload| payload.contains("interrupted"));
                    let payload = match self.limit.reached() {
                        Some(message) if interrupted => {
                            Some(json!({"name": "Error", "message": message}).to_string())
                        }
                        _ => payload,
                    };
                    self.done = Some(Done { ok, payload, writes });
                }
                VmEvent::Call {
                    target,
                    id,
                    name,
                    args,
                } => {
                    if target == "global" {
                        let result = execute_global(&name, args.as_deref(), self.tools);
                        self.settle(id, result.map(|value| Some(value.to_string())))?;
                        settled_global = true;
                    } else {
                        self.pending.insert(id);
                        let request = ToolRequest {
                            id,
                            name,
                            args,
                            reply: self.reply.clone(),
                        };
                        if self.calls.send(request).is_err() {
                            self.pending.remove(&id);
                            return Err("the session stopped while the script was starting a tool".into());
                        }
                    }
                }
            }
        }
        Ok(settled_global)
    }

    fn settle(&self, id: u32, result: Result<Option<String>, String>) -> Result<(), String> {
        let (ok, payload) = match result {
            Ok(payload) => (true, payload),
            Err(error) => (false, Some(error)),
        };
        let none: Option<String> = None;
        let settled = self.prelude.settle.call::<_, ()>((id, ok, payload, none));
        settled
            .catch(self.ctx)
            .map_err(|error| self.limit.explain(error_text(error)))
    }
}

fn run_worker(config: WorkerConfig) -> WorkerOutcome {
    let WorkerConfig {
        code,
        tools,
        tools_json,
        globals_json,
        store_json,
        calls,
        cancel,
        timeout,
    } = config;
    let started = Instant::now();
    let fail = |error: String| WorkerOutcome {
        done: None,
        error: Some(error),
        output: Vec::new(),
        wall_time: started.elapsed(),
    };
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return fail(error_text(error)),
    };
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_SIZE);
    let limit = Rc::new(Limit {
        cancel,
        deadline: started + timeout,
        timeout,
    });
    let interrupt = limit.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || interrupt.reached().is_some())));
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => return fail(error_text(error)),
    };
    context.with(|ctx| {
        let events = Rc::new(RefCell::new(Vec::new()));
        let prelude = match Prelude::load(&ctx, events.clone(), tools_json, globals_json, store_json) {
            Ok(prelude) => prelude,
            Err(error) => return fail(limit.explain(error)),
        };
        let source = format!("(async () => {{{code}\n}})");
        let user: JsValue = match ctx.eval(source).catch(&ctx) {
            Ok(user) => user,
            Err(error) => return fail(limit.explain(error_text(error))),
        };
        if let Err(error) = prelude.run.call::<_, ()>((user,)).catch(&ctx) {
            return WorkerOutcome {
                output: printed(&events),
                ..fail(limit.explain(error_text(error)))
            };
        }

        let (reply, responses) = sync::mpsc::channel();
        let mut script = RunningScript {
            ctx: &ctx,
            prelude,
            events: &events,
            limit: &limit,
            tools: &tools,
            calls: &calls,
            reply,
            responses,
            pending: HashSet::new(),
            output: Vec::new(),
            done: None,
        };
        let error = script.finish().err();
        let RunningScript { mut output, done, .. } = script;
        output.extend(printed(&events));
        WorkerOutcome {
            done,
            error,
            output,
            wall_time: started.elapsed(),
        }
    })
}

async fn execute(session: Arc<session::Session>, plugin: String, script: String) -> OpResult<Value> {
    let (code, options) = split_options(&script).map_err(PluginError::new)?;
    let tools = parse_tools(session.tools.definitions());
    let max_output_chars = options
        .max_output_tokens
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
        .saturating_mul(CHARS_PER_TOKEN);
    let store = session.hub.read(|state| {
        state
            .plugin_state
            .get(&plugin)
            .and_then(|plugin| plugin.get("store").cloned())
            .unwrap_or_else(|| json!({}))
    });
    let store_json = serde_json::to_string(&serialize_store(&store))?;
    let tools_json = serde_json::to_string(
        &tools
            .iter()
            .map(|tool| json!({"name": tool.name, "jsName": tool.js_name, "description": tool.description}))
            .collect::<Vec<_>>(),
    )?;
    let globals_json = serde_json::to_string(&json!([
        {"name": "api", "spread": true},
        {"name": "searchTools", "spread": true},
        {"name": "describeTool", "spread": true},
        {"name": "describeNamespace", "spread": true},
    ]))?;
    let cancel = session
        .turns
        .current()
        .map(|turn| turn.cancel)
        .unwrap_or_else(|| session.shutdown.clone());
    let worker_cancel = cancel.child_token();
    let _worker_guard = worker_cancel.clone().drop_guard();
    let (call_tx, mut call_rx) = mpsc::unbounded_channel::<ToolRequest>();
    let (done_tx, done_rx) = oneshot::channel::<WorkerOutcome>();
    let thread_cancel = worker_cancel.clone();
    let timeout = options
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT);
    let worker_tools = tools_json.clone();
    let worker_tool_list = tools.clone();
    thread::Builder::new()
        .name("codemode".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            let config = WorkerConfig {
                code,
                tools: worker_tool_list,
                tools_json: worker_tools,
                globals_json,
                store_json,
                calls: call_tx,
                cancel: thread_cancel,
                timeout,
            };
            let outcome =
                panic::catch_unwind(AssertUnwindSafe(|| run_worker(config))).unwrap_or_else(|panic| {
                    let message = if let Some(text) = panic.downcast_ref::<&str>() {
                        *text
                    } else if let Some(text) = panic.downcast_ref::<String>() {
                        text.as_str()
                    } else {
                        "unknown panic"
                    };
                    WorkerOutcome {
                        done: None,
                        error: Some(format!("the codemode worker panicked: {message}")),
                        output: Vec::new(),
                        wall_time: Duration::ZERO,
                    }
                });
            let _ = done_tx.send(outcome);
        })
        .map_err(PluginError::new)?;

    let tool_gate = Arc::new(RwLock::new(()));
    let mut done_rx = done_rx;
    loop {
        tokio::select! {
            request = call_rx.recv() => {
                let Some(request) = request else {
                    continue;
                };
                if request.name == "codemode" {
                    let _ = request.reply.send(ToolResponse {
                        id: request.id,
                        result: Err("scripts cannot start other codemode scripts".into()),
                    });
                    continue;
                }
                let parallel = tools
                    .iter()
                    .find(|tool| tool.name == request.name)
                    .is_some_and(|tool| tool.parallel);
                let session = session.clone();
                let cancel = worker_cancel.clone();
                let gate = tool_gate.clone();
                tokio::spawn(async move {
                    let Some(_gate) = acquire_tool_gate(gate, parallel, &cancel).await else {
                        let _ = request.reply.send(ToolResponse {
                            id: request.id,
                            result: Err("cancelled by the user".into()),
                        });
                        return;
                    };
                    let input = match request.args.as_deref() {
                        Some(json) => match serde_json::from_str(json) {
                            Ok(input) => input,
                            Err(error) => {
                                let _ = request.reply.send(ToolResponse {
                                    id: request.id,
                                    result: Err(format!("the tool arguments are not valid JSON: {error}")),
                                });
                                return;
                            }
                        },
                        None => json!({}),
                    };
                    let call = tools::ToolCall::new(CallId::generate(), request.name.clone(), input);
                    let turn = session.turns.current();
                    let result = session
                        .tools
                        .run(call, turn.as_ref().map(|turn| &turn.id), &cancel)
                        .await;
                    let response = match result {
                        Ok(result) if !result.is_error => Ok(Some(content_value(&result.content).to_string())),
                        Ok(result) => Err(content_error(&result.content)),
                        Err(error) => Err(error.message),
                    };
                    let _ = request.reply.send(ToolResponse {
                        id: request.id,
                        result: response,
                    });
                });
            }
            outcome = &mut done_rx => {
                let outcome = outcome.map_err(|_| PluginError::new("the codemode worker stopped"))?;
                apply_store_writes(&session, &plugin, outcome.done.as_ref())?;
                return Ok(format_result(outcome, max_output_chars));
            }
        }
    }
}

pub async fn run(session: Arc<session::Session>, plugin: String, args: Value) -> OpResult<Value> {
    let script = args["script"]
        .as_str()
        .ok_or_else(|| PluginError::new("script must be a string"))?
        .to_owned();
    execute(session, plugin, script).await
}

#[cfg(test)]
mod tests {
    use super::{
        CodemodeTool, WorkerConfig, WorkerOutcome, api_answer, first_sentence, format_result, identifier,
        namespace_tools, parse_tools, run_worker, search_tools, truncate_middle, ts_type,
    };
    use serde_json::{Map, Value, json};
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn tool(name: &str, description: &str) -> Value {
        json!({"name": name, "description": description, "parameters": {"type": "object"}})
    }

    fn ts(schema: Value) -> String {
        ts_type(&schema, &schema, 0)
    }

    fn run_script(code: &str, timeout: Duration) -> WorkerOutcome {
        let (calls, _requests) = mpsc::unbounded_channel();
        run_worker(WorkerConfig {
            code: code.into(),
            tools: Vec::new(),
            tools_json: "[]".into(),
            globals_json: "[]".into(),
            store_json: "{}".into(),
            calls,
            cancel: CancellationToken::new(),
            timeout,
        })
    }

    fn shown(outcome: WorkerOutcome) -> String {
        let result = format_result(outcome, 40_000);
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }

    #[test]
    fn signatures_are_valid_typescript() {
        let choice = json!({"anyOf": [{"type": "string"}, {"type": "number"}]});
        assert_eq!(
            ts(json!({"type": "array", "items": choice})),
            "(string | number)[]"
        );
        assert_eq!(
            ts(
                json!({"type": "object", "properties": {"Content-Type": {"type": "string"}, "ok": {"type": "boolean"}}})
            ),
            r#"{ "Content-Type"?: string; ok?: boolean }"#
        );
    }

    #[test]
    fn signatures_understand_the_schemas_that_servers_send() {
        assert_eq!(ts(json!({"type": ["string", "null"]})), "string | null");
        assert_eq!(ts(json!({"const": "fast"})), r#""fast""#);
        assert_eq!(
            ts(json!({"properties": {"id": {"type": "string"}}, "required": ["id"]})),
            "{ id: string }"
        );
        assert_eq!(
            ts(json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "name": {"type": "string"}},
                "anyOf": [{"required": ["id"]}, {"required": ["name"]}],
            })),
            "{ id?: string; name?: string }"
        );
        assert_eq!(
            ts(json!({
                "$defs": {"Port": {"type": "integer"}},
                "allOf": [{"$ref": "#/$defs/Port"}],
            })),
            "number"
        );
        assert_eq!(
            ts(json!({"type": "object", "properties": {
                "from": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "to": {"$ref": "#/properties/from/anyOf/0"},
            }})),
            "{ from?: string | null; to?: string }"
        );
    }

    #[test]
    fn signatures_never_leave_out_a_required_field() {
        let mut properties = Map::new();
        for letter in 'a'..='m' {
            properties.insert(letter.to_string(), json!({"type": "string"}));
        }
        properties.insert("target".into(), json!({"type": "string"}));
        let signature = ts(json!({"type": "object", "properties": properties, "required": ["target"]}));
        assert!(signature.contains("; target: string"), "{signature}");
        assert!(signature.contains("/* also optional: l, m */"), "{signature}");
    }

    #[test]
    fn summaries_end_at_a_sentence_and_not_inside_a_word() {
        assert_eq!(
            first_sentence("\nReads config.json in v1.2 format. Then more."),
            "Reads config.json in v1.2 format."
        );
        assert_eq!(first_sentence("First line\nsecond"), "First line");
    }

    #[test]
    fn a_search_takes_a_namespace_with_or_without_its_prefix() {
        let tools = parse_tools(json!([tool("mcp__docs__search", "Searches the docs")]));
        for namespace in ["docs", "mcp__docs"] {
            let answer = api_answer(&tools, &[json!({"query": "search", "namespace": namespace})]).unwrap();
            assert!(
                answer
                    .as_str()
                    .unwrap()
                    .contains("declare function mcp__docs__search"),
                "{answer}"
            );
        }
    }

    #[test]
    fn colliding_tools_are_described_by_the_names_that_call_them() {
        let tools = parse_tools(json!([tool("a-b", "The hyphen"), tool("a_b", "The exact")]));
        assert_eq!(
            api_answer(&tools, &[json!("a_b")]).unwrap(),
            json!("The exact\n\ndeclare function a_b(input: Record<string, unknown>): Promise<unknown>;")
        );
        assert_eq!(
            api_answer(&tools, &[json!("a-b")]).unwrap(),
            json!("The hyphen\n\ntools[\"a-b\"](input: Record<string, unknown>): Promise<unknown>;")
        );
    }

    #[test]
    fn truncation_counts_every_character_it_removes() {
        let mut text = "あ".repeat(1000);
        truncate_middle(&mut text, 100);
        assert_eq!(
            text,
            "ああああああああああ\n(... 980 characters omitted ...)\nああああああああああ"
        );
    }

    #[test]
    fn half_an_emoji_does_not_lose_the_result() {
        let minute = Duration::from_secs(60);
        assert!(shown(run_script("return '😀'.slice(0, 1) + 'ok'", minute)).ends_with("\n\u{fffd}ok"));
        assert!(shown(run_script("text('😀'.slice(0, 1) + 'ok')", minute)).ends_with("\n\u{fffd}ok"));
        assert!(shown(run_script(r"return ['\\ud83d']", minute)).ends_with(r#"["\\ud83d"]"#));
        let outcome = run_script("store('key', '😀'.slice(0, 1))", minute);
        assert_eq!(
            outcome.done.unwrap().writes.unwrap(),
            r#"[["key","\"\\ufffd\""]]"#
        );
    }

    #[test]
    fn a_script_that_times_out_keeps_what_it_printed() {
        for code in [
            "text('progress'); while (true) {}",
            "await null; text('progress'); while (true) {}",
            "text('progress'); while (true) await null",
        ] {
            let answer = shown(run_script(code, Duration::from_millis(500)));
            assert!(
                answer.ends_with("\nScript error: the script timed out after 500 ms\nprogress"),
                "{code}: {answer}"
            );
        }
    }

    #[test]
    fn errors_show_only_the_frames_of_the_script() {
        let answer = shown(run_script("throw new Error('broken')", Duration::from_secs(60)));
        assert!(answer.contains("Error: broken\n    at <anonymous>"), "{answer}");
        assert!(!answer.contains("at run"), "{answer}");
    }

    #[test]
    fn large_images_fit_into_the_memory_of_a_script() {
        let code = "image('data:image/png;base64,iVBORw0KGg' + 'A'.repeat(4 * 1024 * 1024 - 2))";
        let result = format_result(run_script(code, Duration::from_secs(60)), 40_000);
        assert_eq!(result["is_error"], false, "{}", result["content"][0]);
        assert_eq!(result["content"][1]["media_type"], "image/png");
    }

    fn namespace_tool(name: &str) -> CodemodeTool {
        CodemodeTool {
            name: name.into(),
            js_name: identifier(name),
            description: "lookup".into(),
            parameters: json!({"type": "object"}),
            parallel: true,
        }
    }

    #[test]
    fn exact_namespace_wins_over_another_servers_normalized_name() {
        let tools = [
            namespace_tool("mcp__docs__lookup"),
            namespace_tool("mcp__mcp-docs__lookup"),
        ];

        let found = namespace_tools(&tools, "mcp__docs");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__docs__lookup");
        let results = search_tools(&tools, "lookup", 6, Some("mcp__docs"));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["name"], "mcp__docs__lookup");
        let found = namespace_tools(&tools, "MCP__DOCS");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__docs__lookup");
    }

    #[test]
    fn normalized_full_namespace_aliases_match_one_server() {
        let tools = [
            namespace_tool("mcp__docs__lookup"),
            namespace_tool("mcp__mcp-docs__lookup"),
        ];

        let found = namespace_tools(&tools, "mcp__mcp_docs");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__mcp-docs__lookup");
    }

    #[test]
    fn namespace_case_fallback_preserves_separators() {
        let tools = [
            namespace_tool("mcp__docs-api__lookup"),
            namespace_tool("mcp__docs_api__lookup"),
        ];

        let found = namespace_tools(&tools, "MCP__DOCS-API");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__docs-api__lookup");
        let found = namespace_tools(&tools, "MCP__DOCS_API");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__docs_api__lookup");
    }

    #[test]
    fn shorthand_namespace_still_matches_the_mcp_prefix() {
        let tools = [
            namespace_tool("mcp__docs__lookup"),
            namespace_tool("mcp__mcp-docs__lookup"),
        ];

        let found = namespace_tools(&tools, "docs");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__docs__lookup");
        let found = namespace_tools(&tools, "mcp__mcp-docs");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "mcp__mcp-docs__lookup");
    }
}
