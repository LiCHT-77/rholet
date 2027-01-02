use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum ModelMessageRef<'a> {
    User { id: &'a MessageId, blocks: &'a [Block] },
    Assistant { id: &'a MessageId, blocks: &'a [Block] },
    Tool { results: Vec<ToolResultRef<'a>> },
}

#[derive(Serialize)]
struct ToolResultRef<'a> {
    call_id: &'a CallId,
    name: &'a str,
    content: &'a [Block],
    is_error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, strum::IntoStaticStr)]
#[cfg_attr(test, derive(strum::VariantNames))]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "session.created")]
    #[strum(serialize = "session.created")]
    SessionCreated { meta: SessionMeta },
    #[serde(rename = "session.updated")]
    #[strum(serialize = "session.updated")]
    SessionUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_from_config: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort_from_config: Option<bool>,
        #[serde(default, skip_serializing_if = "is_false")]
        clear_model: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        clear_effort: bool,
    },
    #[serde(rename = "turn.started")]
    #[strum(serialize = "turn.started")]
    TurnStarted { turn_id: TurnId },
    #[serde(rename = "turn.finished")]
    #[strum(serialize = "turn.finished")]
    TurnFinished { turn_id: TurnId, outcome: TurnOutcome },
    #[serde(rename = "prompt.queued")]
    #[strum(serialize = "prompt.queued")]
    PromptQueued { prompt: QueuedPrompt },
    #[serde(rename = "prompt.dequeued")]
    #[strum(serialize = "prompt.dequeued")]
    PromptDequeued {
        prompt_id: PromptId,
        /// The turn that consumed the prompt. Absent when the prompt was dropped before running.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
    },
    #[serde(rename = "message.started")]
    #[strum(serialize = "message.started")]
    MessageStarted { message: ChatMessage },
    #[serde(rename = "message.block")]
    #[strum(serialize = "message.block")]
    MessageBlock { message_id: MessageId, block: Block },
    #[serde(rename = "message.delta")]
    #[strum(serialize = "message.delta")]
    MessageDelta {
        message_id: MessageId,
        kind: DeltaKind,
        text: String,
    },
    #[serde(rename = "message.finished")]
    #[strum(serialize = "message.finished")]
    MessageFinished { message: ChatMessage },
    #[serde(rename = "message.discarded")]
    #[strum(serialize = "message.discarded")]
    MessageDiscarded { message_id: MessageId },
    #[serde(rename = "tool.started")]
    #[strum(serialize = "tool.started")]
    ToolStarted { run: ToolRun },
    #[serde(rename = "tool.status")]
    #[strum(serialize = "tool.status")]
    ToolStatusChanged { call_id: CallId, status: ToolStatus },
    #[serde(rename = "tool.output")]
    #[strum(serialize = "tool.output")]
    ToolOutput { call_id: CallId, text: String },
    #[serde(rename = "tool.finished")]
    #[strum(serialize = "tool.finished")]
    ToolFinished {
        call_id: CallId,
        status: ToolStatus,
        content: Vec<Block>,
    },
    #[serde(rename = "exec.started")]
    #[strum(serialize = "exec.started")]
    ExecStarted { exec: Exec },
    #[serde(rename = "exec.finished")]
    #[strum(serialize = "exec.finished")]
    ExecFinished {
        exec_id: ExecId,
        status: ExecStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_signal: Option<i32>,
        finished_at: u64,
    },
    #[serde(rename = "approval.requested")]
    #[strum(serialize = "approval.requested")]
    ApprovalRequested { approval: Approval },
    #[serde(rename = "approval.resolved")]
    #[strum(serialize = "approval.resolved")]
    ApprovalResolved {
        approval_id: ApprovalId,
        decision: Decision,
    },
    #[serde(rename = "elicitation.requested")]
    #[strum(serialize = "elicitation.requested")]
    ElicitationRequested { elicitation: Elicitation },
    #[serde(rename = "elicitation.resolved")]
    #[strum(serialize = "elicitation.resolved")]
    ElicitationResolved {
        elicitation_id: ElicitationId,
        action: ElicitationAction,
    },
    #[serde(rename = "plugin.updated")]
    #[strum(serialize = "plugin.updated")]
    PluginUpdated { plugin: PluginInfo },
    #[serde(rename = "plugin.state")]
    #[strum(serialize = "plugin.state")]
    PluginStateChanged {
        plugin: String,
        key: String,
        value: Value,
    },
    /// The set of slash commands changed. Clients should fetch `command.list` again.
    #[serde(rename = "commands.changed")]
    #[strum(serialize = "commands.changed")]
    CommandsChanged,
    #[serde(rename = "notice")]
    #[strum(serialize = "notice")]
    Notice { notice: Notice },
    /// A durable write failed. This event is deliberately volatile: after a restart the session
    /// is again the last state that was fully written to the journal.
    #[serde(rename = "persistence.failed")]
    #[strum(serialize = "persistence.failed")]
    PersistenceFailed { error: String },
    #[serde(rename = "custom")]
    #[strum(serialize = "custom")]
    Custom {
        plugin: String,
        name: String,
        payload: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub at: u64,
    #[serde(flatten)]
    pub event: Event,
}

const MAX_NOTICES: usize = 200;
pub const MAX_LIVE_OUTPUT: usize = 64 * 1024;

pub fn keep_tail(text: &mut String, max: usize) {
    text.drain(..text.ceil_char_boundary(text.len().saturating_sub(max)));
}

impl ChatMessage {
    /// Extends the open block, or opens a new one when the kind changes.
    pub fn push_delta(&mut self, kind: DeltaKind, text: &str) {
        match (kind, self.blocks.last_mut()) {
            (DeltaKind::Text, Some(Block::Text { text: tail }))
            | (
                DeltaKind::Thinking,
                Some(Block::Thinking {
                    text: tail,
                    provider_data: None,
                }),
            ) => tail.push_str(text),
            (DeltaKind::Text, _) => self.blocks.push(Block::Text { text: text.into() }),
            (DeltaKind::Thinking, _) => self.blocks.push(Block::Thinking {
                text: text.into(),
                provider_data: None,
            }),
        }
    }
}

impl Event {
    /// Whether the event belongs in the journal. The rest is either superseded by a later
    /// durable event or rebuilt when the session process starts.
    pub fn is_durable(&self) -> bool {
        !matches!(
            self,
            Self::MessageStarted { .. }
                | Self::MessageBlock { .. }
                | Self::MessageDelta { .. }
                | Self::MessageDiscarded { .. }
                | Self::PersistenceFailed { .. }
                | Self::ToolOutput { .. }
                | Self::PluginUpdated { .. }
                | Self::CommandsChanged
                | Self::Custom { .. }
        )
    }

    pub fn kind(&self) -> &'static str {
        self.into()
    }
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
    pub fn new(meta: SessionMeta) -> Self {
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
            usage: Usage::default(),
        }
    }

    pub fn status(&self) -> SessionStatus {
        if self.persistence_error.is_some() {
            SessionStatus::Failed
        } else if !self.approvals.is_empty() {
            SessionStatus::WaitingApproval
        } else if !self.elicitations.is_empty() {
            SessionStatus::WaitingInput
        } else if self.turn.is_some() || !self.queue.is_empty() {
            SessionStatus::Running
        } else {
            SessionStatus::Idle
        }
    }

    pub fn tool(&self, id: &CallId) -> Option<&ToolRun> {
        self.tools.iter().rev().find(|t| &t.call_id == id)
    }

    fn tool_mut(&mut self, id: &CallId) -> Option<&mut ToolRun> {
        self.tools.iter_mut().rev().find(|t| &t.call_id == id)
    }

    fn message_mut(&mut self, id: &MessageId) -> Option<&mut ChatMessage> {
        self.messages.iter_mut().rev().find(|m| &m.id == id)
    }

    /// The single definition of how an event changes a session. Session processes and Rust
    /// clients both fold with it, so a snapshot plus later events equals a later snapshot.
    pub fn apply(&mut self, event: &Event) {
        match event {
            Event::SessionCreated { .. }
            | Event::SessionUpdated { .. }
            | Event::TurnStarted { .. }
            | Event::TurnFinished { .. }
            | Event::PersistenceFailed { .. } => self.apply_session(event),
            Event::PromptQueued { prompt } => self.queue.push(prompt.clone()),
            Event::PromptDequeued { prompt_id, .. } => self.queue.retain(|p| &p.id != prompt_id),
            Event::MessageStarted { .. }
            | Event::MessageBlock { .. }
            | Event::MessageDelta { .. }
            | Event::MessageFinished { .. }
            | Event::MessageDiscarded { .. } => self.apply_message(event),
            Event::ToolStarted { .. }
            | Event::ToolStatusChanged { .. }
            | Event::ToolOutput { .. }
            | Event::ToolFinished { .. } => self.apply_tool(event),
            Event::ExecStarted { .. } | Event::ExecFinished { .. } => self.apply_exec(event),
            Event::ApprovalRequested { .. }
            | Event::ApprovalResolved { .. }
            | Event::ElicitationRequested { .. }
            | Event::ElicitationResolved { .. } => self.apply_user_request(event),
            Event::PluginUpdated { .. } | Event::PluginStateChanged { .. } => self.apply_plugin(event),
            Event::Notice { notice } => {
                self.notices.push(notice.clone());
                if self.notices.len() > MAX_NOTICES {
                    self.notices.remove(0);
                }
            }
            Event::CommandsChanged | Event::Custom { .. } => {}
        }
    }

    fn apply_session(&mut self, event: &Event) {
        match event {
            Event::SessionCreated { meta } => self.meta = meta.clone(),
            Event::SessionUpdated {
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
            Event::TurnStarted { turn_id } => self.turn = Some(turn_id.clone()),
            Event::TurnFinished { turn_id, outcome } => {
                self.turn = None;
                self.last_turn = Some(turn_id.clone());
                self.last_outcome = Some(outcome.clone());
                self.turn_outcomes.insert(turn_id.clone(), outcome.clone());
            }
            Event::PersistenceFailed { error } => self.persistence_error = Some(error.clone()),
            _ => unreachable!("{} is not a session event", event.kind()),
        }
    }

    fn apply_message(&mut self, event: &Event) {
        match event {
            Event::MessageStarted { message } => self.messages.push(message.clone()),
            Event::MessageBlock { message_id, block } => {
                if let Some(message) = self.message_mut(message_id) {
                    message.blocks.push(block.clone());
                }
            }
            Event::MessageDelta {
                message_id,
                kind,
                text,
            } => {
                if let Some(message) = self.message_mut(message_id) {
                    message.push_delta(*kind, text);
                }
            }
            Event::MessageFinished { message } => {
                self.usage += message.usage.unwrap_or_default();
                match self.message_mut(&message.id) {
                    Some(existing) => *existing = message.clone(),
                    None => self.messages.push(message.clone()),
                }
            }
            Event::MessageDiscarded { message_id } => self.messages.retain(|m| &m.id != message_id),
            _ => unreachable!("{} is not a message event", event.kind()),
        }
    }

    fn apply_tool(&mut self, event: &Event) {
        match event {
            Event::ToolStarted { run } => match self.tool_mut(&run.call_id) {
                Some(existing) => *existing = run.clone(),
                None => self.tools.push(run.clone()),
            },
            Event::ToolStatusChanged { call_id, status } => {
                if let Some(run) = self.tool_mut(call_id) {
                    run.status = *status;
                }
            }
            Event::ToolOutput { call_id, text } => {
                if let Some(run) = self.tool_mut(call_id) {
                    run.output.push_str(text);
                    keep_tail(&mut run.output, MAX_LIVE_OUTPUT);
                }
            }
            Event::ToolFinished {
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

    fn apply_exec(&mut self, event: &Event) {
        match event {
            Event::ExecStarted { exec } => {
                self.execs.retain(|existing| existing.id != exec.id);
                self.execs.push(exec.clone());
            }
            Event::ExecFinished {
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
    fn apply_user_request(&mut self, event: &Event) {
        match event {
            Event::ApprovalRequested { approval } => {
                self.approvals.retain(|a| a.id != approval.id);
                self.approvals.push(approval.clone());
            }
            Event::ApprovalResolved { approval_id, .. } => self.approvals.retain(|a| &a.id != approval_id),
            Event::ElicitationRequested { elicitation } => {
                self.elicitations.retain(|e| e.id != elicitation.id);
                self.elicitations.push(elicitation.clone());
            }
            Event::ElicitationResolved { elicitation_id, .. } => {
                self.elicitations.retain(|e| &e.id != elicitation_id)
            }
            _ => unreachable!("{} is not a request to the user", event.kind()),
        }
    }

    fn apply_plugin(&mut self, event: &Event) {
        match event {
            Event::PluginUpdated { plugin } => {
                match self.plugins.iter_mut().find(|p| p.name == plugin.name) {
                    Some(existing) => *existing = plugin.clone(),
                    None => self.plugins.push(plugin.clone()),
                }
            }
            Event::PluginStateChanged { plugin, key, value } => {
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
    pub fn model_messages(&self) -> Vec<ModelMessage> {
        self.model_messages_after(None).0
    }

    /// The model conversation after `cover`, without cloning the covered prefix. The boolean is
    /// false when the cover is not in the conversation and the full conversation was returned.
    pub fn model_messages_after(&self, cover: Option<&MessageId>) -> (Vec<ModelMessage>, bool) {
        let (messages, covered) = self.model_message_refs_after(cover);
        let messages = messages
            .into_iter()
            .map(|message| match message {
                ModelMessageRef::User { id, blocks } => ModelMessage::User {
                    id: id.clone(),
                    blocks: blocks.to_vec(),
                },
                ModelMessageRef::Assistant { id, blocks } => ModelMessage::Assistant {
                    id: id.clone(),
                    blocks: blocks.to_vec(),
                },
                ModelMessageRef::Tool { results } => ModelMessage::Tool {
                    results: results
                        .into_iter()
                        .map(|result| ToolResult {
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
        cover: Option<&MessageId>,
    ) -> Result<(String, bool), serde_json::Error> {
        let (messages, covered) = self.model_message_refs_after(cover);
        Ok((serde_json::to_string(&messages)?, covered))
    }

    fn model_message_refs_after(&self, cover: Option<&MessageId>) -> (Vec<ModelMessageRef<'_>>, bool) {
        let position = cover.and_then(|id| self.messages.iter().position(|m| &m.id == id));
        let start = position.map_or(0, |i| i + 1);
        let tools: std::collections::HashMap<_, _> =
            self.tools.iter().map(|run| (run.call_id.as_str(), run)).collect();
        let mut out = Vec::with_capacity(self.messages.len() - start);
        for message in &self.messages[start..] {
            let (id, blocks) = (&message.id, message.blocks.as_slice());
            if message.role == Role::User {
                out.push(ModelMessageRef::User { id, blocks });
                continue;
            }
            let results: Vec<_> = blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ToolCall { id, .. } => {
                        tools.get(id.as_str()).copied().filter(|r| r.status.is_finished())
                    }
                    _ => None,
                })
                .map(|run| ToolResultRef {
                    call_id: &run.call_id,
                    name: &run.name,
                    content: &run.content,
                    is_error: run.status != ToolStatus::Completed,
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
            .find(|m| m.role == Role::Assistant)
            .map(ChatMessage::text)
    }

    /// The newest assistant text produced by one turn, never an answer left over from an earlier one.
    pub fn final_text_for_turn(&self, turn_id: &TurnId) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && m.turn_id.as_ref() == Some(turn_id))
            .map(ChatMessage::text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state() -> SessionState {
        SessionState::new(SessionMeta {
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
            let event: Event = serde_json::from_str(text).unwrap();
            assert_eq!(serde_json::to_string(&event).unwrap(), text);
            assert_eq!(serde_json::to_value(&event).unwrap()["type"], event.kind());
            s.apply(&event);
            kinds.push(event.kind());
        }
        assert_eq!(kinds, <Event as strum::VariantNames>::VARIANTS);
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
        assert!(matches!(&messages[0], ModelMessage::User { id, .. } if id.as_str() == "new"));
        let (messages, covered) = s.model_messages_after(Some(&"missing".into()));
        assert!(!covered);
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn a_pending_approval_outranks_a_running_turn() {
        let mut s = state();
        assert_eq!(s.status(), SessionStatus::Idle);
        fold(&mut s, json!([{"type": "turn.started", "turn_id": "t"}]));
        assert_eq!(s.status(), SessionStatus::Running);
        fold(
            &mut s,
            json!([{"type": "approval.requested", "approval": {"id": "a", "title": "x", "created_at": 1}}]),
        );
        assert_eq!(s.status(), SessionStatus::WaitingApproval);
        fold(
            &mut s,
            json!([{"type": "approval.resolved", "approval_id": "a", "decision": "deny"}]),
        );
        assert_eq!(s.status(), SessionStatus::Running);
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
        keep_tail(&mut text, 9);
        assert_eq!(text, "日本語");
        keep_tail(&mut text, 8);
        assert_eq!(text, "本語");
        keep_tail(&mut text, 3);
        assert_eq!(text, "語");
        keep_tail(&mut text, 0);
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
        let updated: Event =
            serde_json::from_value(json!({"type": "session.updated", "clear_model": true})).unwrap();
        assert_eq!(
            serde_json::to_value(updated).unwrap(),
            json!({"type": "session.updated", "clear_model": true})
        );
    }
}
