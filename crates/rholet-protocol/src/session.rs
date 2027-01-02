use crate::events;
use crate::ids;
use crate::records;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const MAX_NOTICES: usize = 200;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(flatten)]
    pub meta: records::SessionMeta,
    pub turn: Option<ids::TurnId>,
    #[serde(default)]
    pub last_turn: Option<ids::TurnId>,
    pub last_outcome: Option<records::TurnOutcome>,
    /// Outcomes by turn, so a client can correlate a prompt with its own turn even when a
    /// later turn has already finished.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub turn_outcomes: BTreeMap<ids::TurnId, records::TurnOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_error: Option<String>,
    pub messages: Vec<records::ChatMessage>,
    pub tools: Vec<records::ToolRun>,
    #[serde(default)]
    pub execs: Vec<records::Exec>,
    pub approvals: Vec<records::Approval>,
    #[serde(default)]
    pub elicitations: Vec<records::Elicitation>,
    pub queue: Vec<records::QueuedPrompt>,
    pub notices: Vec<records::Notice>,
    pub plugins: Vec<records::PluginInfo>,
    pub plugin_state: BTreeMap<String, BTreeMap<String, Value>>,
    pub usage: records::Usage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Sequence number of the last event folded into `state`.
    pub seq: u64,
    pub status: records::SessionStatus,
    pub state: SessionState,
    /// Whether older messages were omitted to keep this snapshot within the wire size limit.
    #[serde(default)]
    pub has_history: bool,
    /// Pass this message id as `before` to `session.history` for the omitted older messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_before: Option<ids::MessageId>,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum ModelMessageRef<'a> {
    User {
        id: &'a ids::MessageId,
        blocks: &'a [records::Block],
    },
    Assistant {
        id: &'a ids::MessageId,
        blocks: &'a [records::Block],
    },
    Tool {
        results: Vec<ToolResultRef<'a>>,
    },
}

#[derive(Serialize)]
struct ToolResultRef<'a> {
    call_id: &'a ids::CallId,
    name: &'a str,
    content: &'a [records::Block],
    is_error: bool,
}

/// Changes the model or the effort. Where it came from is only recorded together with a change.
fn update_setting(
    (current, current_from_config): (&mut Option<String>, &mut Option<bool>),
    (new, from_config): (&Option<String>, &Option<bool>),
    clear: bool,
) {
    if clear {
        *current = None;
    } else if new.is_some() {
        current.clone_from(new);
    } else {
        return;
    }
    if from_config.is_some() {
        *current_from_config = *from_config;
    }
}

impl SessionState {
    pub fn new(meta: records::SessionMeta) -> Self {
        Self {
            meta,
            turn: None,
            last_turn: None,
            last_outcome: None,
            turn_outcomes: Default::default(),
            persistence_error: None,
            messages: Vec::new(),
            tools: Vec::new(),
            execs: Vec::new(),
            approvals: Vec::new(),
            elicitations: Vec::new(),
            queue: Vec::new(),
            notices: Vec::new(),
            plugins: Vec::new(),
            plugin_state: Default::default(),
            usage: records::Usage::default(),
        }
    }

    pub fn status(&self) -> records::SessionStatus {
        if self.persistence_error.is_some() {
            records::SessionStatus::Failed
        } else if !self.approvals.is_empty() {
            records::SessionStatus::WaitingApproval
        } else if !self.elicitations.is_empty() {
            records::SessionStatus::WaitingInput
        } else if self.turn.is_some() || !self.queue.is_empty() {
            records::SessionStatus::Running
        } else {
            records::SessionStatus::Idle
        }
    }

    pub fn tool(&self, id: &ids::CallId) -> Option<&records::ToolRun> {
        self.tools.iter().rev().find(|t| &t.call_id == id)
    }

    fn tool_mut(&mut self, id: &ids::CallId) -> Option<&mut records::ToolRun> {
        self.tools.iter_mut().rev().find(|t| &t.call_id == id)
    }

    fn message_mut(&mut self, id: &ids::MessageId) -> Option<&mut records::ChatMessage> {
        self.messages.iter_mut().rev().find(|m| &m.id == id)
    }

    /// The single definition of how an event changes a session. Session processes and Rust
    /// clients both fold with it, so a snapshot plus later events equals a later snapshot.
    pub fn apply(&mut self, event: &events::Event) {
        match event {
            events::Event::SessionCreated { .. }
            | events::Event::SessionUpdated { .. }
            | events::Event::TurnStarted { .. }
            | events::Event::TurnFinished { .. }
            | events::Event::PersistenceFailed { .. } => self.apply_session(event),
            events::Event::PromptQueued { prompt } => self.queue.push(prompt.clone()),
            events::Event::PromptDequeued { prompt_id, .. } => self.queue.retain(|p| &p.id != prompt_id),
            events::Event::MessageStarted { .. }
            | events::Event::MessageBlock { .. }
            | events::Event::MessageDelta { .. }
            | events::Event::MessageFinished { .. }
            | events::Event::MessageDiscarded { .. } => self.apply_message(event),
            events::Event::ToolStarted { .. }
            | events::Event::ToolStatusChanged { .. }
            | events::Event::ToolOutput { .. }
            | events::Event::ToolFinished { .. } => self.apply_tool(event),
            events::Event::ExecStarted { .. } | events::Event::ExecFinished { .. } => self.apply_exec(event),
            events::Event::ApprovalRequested { .. }
            | events::Event::ApprovalResolved { .. }
            | events::Event::ElicitationRequested { .. }
            | events::Event::ElicitationResolved { .. } => self.apply_user_request(event),
            events::Event::PluginUpdated { .. } | events::Event::PluginStateChanged { .. } => {
                self.apply_plugin(event)
            }
            events::Event::Notice { notice } => {
                self.notices.push(notice.clone());
                if self.notices.len() > MAX_NOTICES {
                    self.notices.remove(0);
                }
            }
            events::Event::CommandsChanged | events::Event::Custom { .. } => {}
        }
    }

    fn apply_session(&mut self, event: &events::Event) {
        match event {
            events::Event::SessionCreated { meta } => self.meta = meta.clone(),
            events::Event::SessionUpdated {
                title,
                model,
                effort,
                model_from_config,
                effort_from_config,
                clear_model,
                clear_effort,
            } => {
                let meta = &mut self.meta;
                if title.is_some() {
                    meta.title.clone_from(title);
                }
                update_setting(
                    (&mut meta.model, &mut meta.model_from_config),
                    (model, model_from_config),
                    *clear_model,
                );
                update_setting(
                    (&mut meta.effort, &mut meta.effort_from_config),
                    (effort, effort_from_config),
                    *clear_effort,
                );
            }
            events::Event::TurnStarted { turn_id } => self.turn = Some(turn_id.clone()),
            events::Event::TurnFinished { turn_id, outcome } => {
                self.turn = None;
                self.last_turn = Some(turn_id.clone());
                self.last_outcome = Some(outcome.clone());
                self.turn_outcomes.insert(turn_id.clone(), outcome.clone());
            }
            events::Event::PersistenceFailed { error } => self.persistence_error = Some(error.clone()),
            _ => unreachable!("{} is not a session event", event.kind()),
        }
    }

    fn apply_message(&mut self, event: &events::Event) {
        match event {
            events::Event::MessageStarted { message } => self.messages.push(message.clone()),
            events::Event::MessageBlock { message_id, block } => {
                if let Some(message) = self.message_mut(message_id) {
                    message.blocks.push(block.clone());
                }
            }
            events::Event::MessageDelta {
                message_id,
                kind,
                text,
            } => {
                if let Some(message) = self.message_mut(message_id) {
                    message.push_delta(*kind, text);
                }
            }
            events::Event::MessageFinished { message } => {
                self.usage += message.usage.unwrap_or_default();
                match self.message_mut(&message.id) {
                    Some(existing) => *existing = message.clone(),
                    None => self.messages.push(message.clone()),
                }
            }
            events::Event::MessageDiscarded { message_id } => self.messages.retain(|m| &m.id != message_id),
            _ => unreachable!("{} is not a message event", event.kind()),
        }
    }

    fn apply_tool(&mut self, event: &events::Event) {
        match event {
            events::Event::ToolStarted { run } => match self.tool_mut(&run.call_id) {
                Some(existing) => *existing = run.clone(),
                None => self.tools.push(run.clone()),
            },
            events::Event::ToolStatusChanged { call_id, status } => {
                if let Some(run) = self.tool_mut(call_id) {
                    run.status = *status;
                }
            }
            events::Event::ToolOutput { call_id, text } => {
                if let Some(run) = self.tool_mut(call_id) {
                    run.output.push_str(text);
                    events::keep_tail(&mut run.output, events::MAX_LIVE_OUTPUT);
                }
            }
            events::Event::ToolFinished {
                call_id,
                status,
                content,
            } => {
                if let Some(run) = self.tool_mut(call_id) {
                    run.status = *status;
                    run.content.clone_from(content);
                    run.output.clear();
                }
            }
            _ => unreachable!("{} is not a tool event", event.kind()),
        }
    }

    fn apply_exec(&mut self, event: &events::Event) {
        match event {
            events::Event::ExecStarted { exec } => {
                self.execs.retain(|existing| existing.id != exec.id);
                self.execs.push(exec.clone());
            }
            events::Event::ExecFinished {
                exec_id,
                status,
                exit_code,
                exit_signal,
                finished_at,
            } => {
                if let Some(exec) = self.execs.iter_mut().rev().find(|exec| &exec.id == exec_id) {
                    exec.status = *status;
                    exec.exit_code = *exit_code;
                    exec.exit_signal = *exit_signal;
                    exec.finished_at = Some(*finished_at);
                }
            }
            _ => unreachable!("{} is not an execution event", event.kind()),
        }
    }

    /// Approvals and elicitations: what waits for an answer of the user.
    fn apply_user_request(&mut self, event: &events::Event) {
        match event {
            events::Event::ApprovalRequested { approval } => {
                self.approvals.retain(|a| a.id != approval.id);
                self.approvals.push(approval.clone());
            }
            events::Event::ApprovalResolved { approval_id, .. } => {
                self.approvals.retain(|a| &a.id != approval_id)
            }
            events::Event::ElicitationRequested { elicitation } => {
                self.elicitations.retain(|e| e.id != elicitation.id);
                self.elicitations.push(elicitation.clone());
            }
            events::Event::ElicitationResolved { elicitation_id, .. } => {
                self.elicitations.retain(|e| &e.id != elicitation_id)
            }
            _ => unreachable!("{} is not a request to the user", event.kind()),
        }
    }

    fn apply_plugin(&mut self, event: &events::Event) {
        match event {
            events::Event::PluginUpdated { plugin } => {
                match self.plugins.iter_mut().find(|p| p.name == plugin.name) {
                    Some(existing) => *existing = plugin.clone(),
                    None => self.plugins.push(plugin.clone()),
                }
            }
            events::Event::PluginStateChanged { plugin, key, value } => {
                let entry = self.plugin_state.entry(plugin.clone()).or_default();
                if value.is_null() {
                    entry.remove(key);
                } else {
                    entry.insert(key.clone(), value.clone());
                }
            }
            _ => unreachable!("{} is not a plugin event", event.kind()),
        }
    }

    /// The conversation as a provider sees it: every assistant message that called tools is
    /// followed by the results that exist so far.
    pub fn model_messages(&self) -> Vec<records::ModelMessage> {
        self.model_messages_after(None).0
    }

    /// The model conversation after `cover`, without cloning the covered prefix. The boolean is
    /// false when the cover is not in the conversation and the full conversation was returned.
    pub fn model_messages_after(&self, cover: Option<&ids::MessageId>) -> (Vec<records::ModelMessage>, bool) {
        let (messages, covered) = self.model_message_refs_after(cover);
        let messages = messages
            .into_iter()
            .map(|message| match message {
                ModelMessageRef::User { id, blocks } => records::ModelMessage::User {
                    id: id.clone(),
                    blocks: blocks.to_vec(),
                },
                ModelMessageRef::Assistant { id, blocks } => records::ModelMessage::Assistant {
                    id: id.clone(),
                    blocks: blocks.to_vec(),
                },
                ModelMessageRef::Tool { results } => records::ModelMessage::Tool {
                    results: results
                        .into_iter()
                        .map(|result| records::ToolResult {
                            call_id: result.call_id.clone(),
                            name: result.name.into(),
                            content: result.content.to_vec(),
                            is_error: result.is_error,
                        })
                        .collect(),
                },
            })
            .collect();
        (messages, covered)
    }

    /// Serializes the model conversation without first cloning every message and tool result.
    pub fn model_messages_json_after(
        &self,
        cover: Option<&ids::MessageId>,
    ) -> Result<(String, bool), serde_json::Error> {
        let (messages, covered) = self.model_message_refs_after(cover);
        Ok((serde_json::to_string(&messages)?, covered))
    }

    fn model_message_refs_after(&self, cover: Option<&ids::MessageId>) -> (Vec<ModelMessageRef<'_>>, bool) {
        let position = cover.and_then(|id| self.messages.iter().position(|m| &m.id == id));
        let start = position.map_or(0, |i| i + 1);
        let tools: HashMap<_, _> = self.tools.iter().map(|run| (run.call_id.as_str(), run)).collect();
        let mut out = Vec::with_capacity(self.messages.len() - start);
        for message in &self.messages[start..] {
            let (id, blocks) = (&message.id, message.blocks.as_slice());
            if message.role == records::Role::User {
                out.push(ModelMessageRef::User { id, blocks });
                continue;
            }
            let results: Vec<_> = blocks
                .iter()
                .filter_map(|b| match b {
                    records::Block::ToolCall { id, .. } => {
                        tools.get(id.as_str()).copied().filter(|r| r.status.is_finished())
                    }
                    _ => None,
                })
                .map(|run| ToolResultRef {
                    call_id: &run.call_id,
                    name: &run.name,
                    content: &run.content,
                    is_error: run.status != records::ToolStatus::Completed,
                })
                .collect();
            out.push(ModelMessageRef::Assistant { id, blocks });
            if !results.is_empty() {
                out.push(ModelMessageRef::Tool { results });
            }
        }
        (out, cover.is_some_and(|_| position.is_some()))
    }

    pub fn title(&self) -> Option<&str> {
        self.meta.title.as_deref()
    }

    pub fn final_text(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == records::Role::Assistant)
            .map(records::ChatMessage::text)
    }

    /// The newest assistant text produced by one turn, never an answer left over from an earlier one.
    pub fn final_text_for_turn(&self, turn_id: &ids::TurnId) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == records::Role::Assistant && m.turn_id.as_ref() == Some(turn_id))
            .map(records::ChatMessage::text)
    }
}

#[cfg(test)]
mod tests {
    use super::SessionState;
    use crate::events;
    use crate::records;
    use serde_json::{Value, json};

    fn state() -> SessionState {
        SessionState::new(records::SessionMeta {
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
        })
    }

    fn fold(state: &mut SessionState, events: Value) {
        for event in events.as_array().unwrap() {
            state.apply(&serde_json::from_value(event.clone()).unwrap());
        }
    }

    #[test]
    fn every_event_has_one_name_one_json_form_and_a_place_in_the_state() {
        let mut s = state();
        let mut kinds = Vec::new();
        for text in [
            r#"{"type":"session.created","meta":{"id":"s","cwd":"/","created_at":0,"title":null,"model":null,"parent":null,"depth":0}}"#,
            r#"{"type":"session.updated","title":"t","model":"m","effort":"e","model_from_config":true,"effort_from_config":false}"#,
            r#"{"type":"turn.started","turn_id":"t"}"#,
            r#"{"type":"turn.finished","turn_id":"t","outcome":{"type":"completed"}}"#,
            r#"{"type":"prompt.queued","prompt":{"id":"p","blocks":[]}}"#,
            r#"{"type":"prompt.dequeued","prompt_id":"p","turn_id":"t"}"#,
            r#"{"type":"message.started","message":{"id":"m","role":"assistant","blocks":[],"created_at":1}}"#,
            r#"{"type":"message.block","message_id":"m","block":{"type":"text","text":"a"}}"#,
            r#"{"type":"message.delta","message_id":"m","kind":"text","text":"b"}"#,
            r#"{"type":"message.finished","message":{"id":"m","role":"assistant","blocks":[],"created_at":1}}"#,
            r#"{"type":"message.discarded","message_id":"m"}"#,
            r#"{"type":"tool.started","run":{"call_id":"c","name":"n","input":{},"title":"t","status":"pending","output":"","content":[]}}"#,
            r#"{"type":"tool.status","call_id":"c","status":"running"}"#,
            r#"{"type":"tool.output","call_id":"c","text":"o"}"#,
            r#"{"type":"tool.finished","call_id":"c","status":"completed","content":[]}"#,
            r#"{"type":"exec.started","exec":{"id":"e","pid":1,"command":"x","cwd":"/","log_path":"/l","status":"running","started_at":1}}"#,
            r#"{"type":"exec.finished","exec_id":"e","status":"exited","exit_code":0,"finished_at":2}"#,
            r#"{"type":"approval.requested","approval":{"id":"a","title":"t","detail":"","reason":"","created_at":1}}"#,
            r#"{"type":"approval.resolved","approval_id":"a","decision":"allow"}"#,
            r#"{"type":"elicitation.requested","elicitation":{"id":"q","message":"m","url":"https://a/","created_at":1}}"#,
            r#"{"type":"elicitation.resolved","elicitation_id":"q","action":{"action":"decline"}}"#,
            r#"{"type":"plugin.updated","plugin":{"name":"p","version":"1","description":"","source":"builtin","state":"active"}}"#,
            r#"{"type":"plugin.state","plugin":"p","key":"k","value":1}"#,
            r#"{"type":"commands.changed"}"#,
            r#"{"type":"notice","notice":{"id":"n","level":"info","source":"s","text":"t","created_at":1}}"#,
            r#"{"type":"persistence.failed","error":"e"}"#,
            r#"{"type":"custom","plugin":"p","name":"n","payload":null}"#,
        ] {
            let event: events::Event = serde_json::from_str(text).unwrap();
            assert_eq!(serde_json::to_string(&event).unwrap(), text);
            assert_eq!(serde_json::to_value(&event).unwrap()["type"], event.kind());
            s.apply(&event);
            kinds.push(event.kind());
        }
        assert_eq!(kinds, <events::Event as strum::VariantNames>::VARIANTS);
    }

    #[test]
    fn deltas_extend_the_open_block_and_a_kind_change_opens_a_new_one() {
        let mut s = state();
        fold(
            &mut s,
            json!([
                {"type": "message.started", "message": {"id": "m", "role": "assistant", "blocks": [], "created_at": 1}},
                {"type": "message.delta", "message_id": "m", "kind": "thinking", "text": "hm"},
                {"type": "message.delta", "message_id": "m", "kind": "text", "text": "a"},
                {"type": "message.delta", "message_id": "m", "kind": "text", "text": "b"},
            ]),
        );
        assert_eq!(
            serde_json::to_value(&s.messages[0].blocks).unwrap(),
            json!([{"type": "thinking", "text": "hm"}, {"type": "text", "text": "ab"}])
        );
    }

    #[test]
    fn model_messages_pair_calls_with_finished_results_only() {
        let mut s = state();
        let run = |id: &str| json!({"type": "tool.started", "run": {"call_id": id, "name": "read", "input": {}, "title": "read", "status": "pending"}});
        fold(
            &mut s,
            json!([
                {"type": "message.finished", "message": {"id": "m", "role": "assistant", "created_at": 1, "blocks": [
                    {"type": "tool_call", "id": "1", "name": "read", "input": {}},
                    {"type": "tool_call", "id": "2", "name": "read", "input": {}},
                ]}},
                run("1"), run("2"),
                {"type": "tool.finished", "call_id": "1", "status": "failed", "content": [{"type": "text", "text": "no"}]},
            ]),
        );
        assert_eq!(
            serde_json::to_value(&s.model_messages()[1]).unwrap(),
            json!({"role": "tool", "results": [
                {"call_id": "1", "name": "read", "content": [{"type": "text", "text": "no"}], "is_error": true}
            ]})
        );
        assert_eq!(
            s.model_messages_json_after(None).unwrap().0,
            serde_json::to_string(&s.model_messages()).unwrap()
        );
    }

    #[test]
    fn model_messages_can_start_after_a_covered_message() {
        let mut s = state();
        fold(
            &mut s,
            json!([
                {"type": "message.finished", "message": {"id": "old", "role": "assistant", "created_at": 1, "blocks": []}},
                {"type": "message.finished", "message": {"id": "new", "role": "user", "created_at": 2, "blocks": []}},
            ]),
        );
        let (messages, covered) = s.model_messages_after(Some(&"old".into()));
        assert!(covered);
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], records::ModelMessage::User { id, .. } if id.as_str() == "new"));
        let (messages, covered) = s.model_messages_after(Some(&"missing".into()));
        assert!(!covered);
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn a_pending_approval_outranks_a_running_turn() {
        let mut s = state();
        assert_eq!(s.status(), records::SessionStatus::Idle);
        fold(&mut s, json!([{"type": "turn.started", "turn_id": "t"}]));
        assert_eq!(s.status(), records::SessionStatus::Running);
        fold(
            &mut s,
            json!([{"type": "approval.requested", "approval": {"id": "a", "title": "x", "created_at": 1}}]),
        );
        assert_eq!(s.status(), records::SessionStatus::WaitingApproval);
        fold(
            &mut s,
            json!([{"type": "approval.resolved", "approval_id": "a", "decision": "deny"}]),
        );
        assert_eq!(s.status(), records::SessionStatus::Running);
    }

    #[test]
    fn live_output_keeps_its_newest_64_kib_without_splitting_a_character() {
        let mut s = state();
        fold(
            &mut s,
            json!([
                {"type": "tool.started", "run": {"call_id": "c", "name": "bash", "input": {}, "title": "x", "status": "running"}},
                {"type": "tool.output", "call_id": "c", "text": format!("é{}", "a".repeat(65534))},
            ]),
        );
        assert_eq!(s.tools[0].output, format!("é{}", "a".repeat(65534)));
        fold(
            &mut s,
            json!([{"type": "tool.output", "call_id": "c", "text": "z"}]),
        );
        assert_eq!(s.tools[0].output, format!("{}z", "a".repeat(65534)));

        let mut text = "日本語".to_owned();
        events::keep_tail(&mut text, 9);
        assert_eq!(text, "日本語");
        events::keep_tail(&mut text, 8);
        assert_eq!(text, "本語");
        events::keep_tail(&mut text, 3);
        assert_eq!(text, "語");
        events::keep_tail(&mut text, 0);
        assert_eq!(text, "");
    }

    #[test]
    fn an_execution_started_again_replaces_only_itself() {
        let mut s = state();
        let started = |id: &str, pid: u32| {
            json!({"type": "exec.started", "exec": {"id": id, "pid": pid, "command": "x", "cwd": "/", "log_path": "/l",
                "status": "running", "started_at": 1}})
        };
        fold(&mut s, json!([started("a", 1), started("b", 2), started("a", 3)]));
        let execs: Vec<_> = s.execs.iter().map(|exec| (exec.id.as_str(), exec.pid)).collect();
        assert_eq!(execs, [("b", 2), ("a", 3)]);

        let finished =
            json!([{"type": "exec.finished", "exec_id": "a", "status": "interrupted", "finished_at": 2}]);
        fold(&mut s, finished);
        let finished: Vec<_> = s.execs.iter().map(|exec| exec.status.is_finished()).collect();
        assert_eq!(finished, [false, true]);
    }

    #[test]
    fn only_the_newest_200_notices_are_kept() {
        let mut s = state();
        let notice = |i: usize| json!([{"type": "notice", "notice": {"id": i.to_string(), "level": "info", "source": "t", "text": "x", "created_at": 1}}]);
        for i in 0..200 {
            fold(&mut s, notice(i));
        }
        assert_eq!((s.notices.len(), s.notices[0].id.as_str()), (200, "0"));
        fold(&mut s, notice(200));
        assert_eq!((s.notices.len(), s.notices[0].id.as_str()), (200, "1"));
    }

    #[test]
    fn the_answer_of_a_turn_is_never_taken_from_a_prompt_or_another_turn() {
        let mut s = state();
        let message = |id: &str, role: &str, turn: &str| {
            json!({"type": "message.finished", "message": {"id": id, "role": role, "turn_id": turn, "created_at": 1,
                "blocks": [{"type": "text", "text": id}]}})
        };
        fold(
            &mut s,
            json!([
                message("question 1", "user", "1"),
                message("answer 1", "assistant", "1"),
                message("question 2", "user", "2"),
                message("answer 2", "assistant", "2"),
                message("steering 2", "user", "2"),
                message("question 3", "user", "3"),
            ]),
        );
        let answer = |turn: &str| s.final_text_for_turn(&turn.into());
        assert_eq!(answer("1").as_deref(), Some("answer 1"));
        assert_eq!(answer("2").as_deref(), Some("answer 2"));
        assert_eq!(answer("3"), None);
    }

    #[test]
    fn an_update_is_written_without_the_changes_it_does_not_make() {
        let updated: events::Event =
            serde_json::from_value(json!({"type": "session.updated", "clear_model": true})).unwrap();
        assert_eq!(
            serde_json::to_value(updated).unwrap(),
            json!({"type": "session.updated", "clear_model": true})
        );
    }
}
