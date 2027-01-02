use crate::approvals;
use crate::hub;
use crate::output;
use crate::plugins;
use crate::schema;
use crate::telemetry;
use rholet_plugin::{
    OpResult, PluginError,
    registry::{Entry, Kind},
};
use rholet_protocol::{
    Approval, ApprovalId, Block, CallId, Decision, Event, NoticeLevel, Role, ToolResult, ToolRun, ToolStatus,
    TurnId, now_ms,
};
use serde::{Deserialize, Serialize, ser::SerializeStruct};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Deserialize)]
pub struct ToolCall {
    pub(crate) id: CallId,
    name: String,
    #[serde(default)]
    input: Value,
}

impl ToolCall {
    pub(crate) fn new(id: CallId, name: String, input: Value) -> Self {
        Self { id, name, input }
    }
}

impl Serialize for ToolCall {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut call = serializer.serialize_struct("ToolCall", 4)?;
        call.serialize_field("type", "tool_call")?;
        call.serialize_field("id", &self.id)?;
        call.serialize_field("name", &self.name)?;
        call.serialize_field("input", &self.input)?;
        call.end()
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Verdict {
    Allow,
    Ask {
        #[serde(default)]
        reason: Option<String>,
    },
    Deny {
        #[serde(default)]
        reason: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Output {
    Text(String),
    Full {
        content: Content,
        #[serde(default)]
        is_error: bool,
    },
}

type Finished = (ToolStatus, Vec<Block>);

fn message(status: ToolStatus, text: impl Into<String>) -> Finished {
    (status, vec![Block::Text { text: text.into() }])
}

pub struct Tools {
    hub: Arc<hub::Hub>,
    plugins: Arc<plugins::Plugins>,
    approvals: Arc<approvals::Approvals>,
    outputs: Arc<output::Outputs>,
    telemetry: telemetry::Telemetry,
}

impl Tools {
    pub fn new(
        hub: Arc<hub::Hub>,
        plugins: Arc<plugins::Plugins>,
        approvals: Arc<approvals::Approvals>,
        telemetry: telemetry::Telemetry,
    ) -> Self {
        Self {
            outputs: output::Outputs::start(hub.clone()),
            hub,
            plugins,
            approvals,
            telemetry,
        }
    }

    pub fn output(&self, call_id: CallId, text: &str) {
        self.outputs.push(call_id, text);
    }

    pub fn definitions(&self) -> Value {
        let tools = self.plugins.unique(Kind::Tool);
        tools
            .into_iter()
            .map(|tool| {
                let mut definition = tool.offer.spec;
                definition["name"] = tool.offer.name.into();
                definition["plugin"] = tool.plugin.into();
                definition
            })
            .collect()
    }

    pub async fn run(
        &self,
        mut call: ToolCall,
        turn_id: Option<&TurnId>,
        cancel: &CancellationToken,
    ) -> OpResult<ToolResult> {
        let parent = turn_id.and_then(|turn_id| self.telemetry.turn_context(turn_id));
        let telemetry = self.telemetry.start_child(
            parent,
            "rholet.tool",
            telemetry::attrs(json!({"tool": call.name})),
        );
        let tool = self.plugins.find(Kind::Tool, &call.name);
        let mut access = json!({"kind": "other"});
        let mut ready = Err(message(
            ToolStatus::Failed,
            format!("there is no tool named {}", call.name),
        ));
        if let Some(tool) = tool {
            ready = self
                .prepare(&tool, &mut call, &mut access, cancel)
                .await
                .map(|()| tool);
        }
        let title = access["title"].as_str().unwrap_or(&call.name).to_owned();
        let run = ToolRun {
            call_id: call.id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
            title: title.clone(),
            status: ToolStatus::Pending,
            output: String::new(),
            content: Vec::new(),
        };
        self.hub
            .commit(Event::ToolStarted { run })
            .map_err(PluginError::new)?;
        let (status, content) = match ready {
            Err(finished) => finished,
            Ok(tool) => match self.permit(&call, &title, access, cancel).await {
                Err(finished) => finished,
                Ok(()) => self.execute(&tool, &call, cancel).await,
            },
        };
        let (status, content) = if cancel.is_cancelled() {
            // A tool that notices cancellation may still return the output it captured while
            // stopping its work. Keep that result instead of discarding the evidence of what ran.
            let empty_or_aborted = content
                .iter()
                .all(|block| matches!(block, Block::Text { text } if text.is_empty() || text == "aborted"));
            if empty_or_aborted {
                message(ToolStatus::Cancelled, "cancelled by the user")
            } else {
                (ToolStatus::Cancelled, content)
            }
        } else {
            (status, content)
        };
        let finished = self.finish(&call.id, status, content.clone());
        finish_tool_telemetry(
            telemetry,
            status,
            &content,
            finished.as_ref().err().map(String::as_str),
        );
        finished.map_err(PluginError::new)?;
        if status == ToolStatus::Cancelled {
            return Err(PluginError::aborted());
        }
        Ok(ToolResult {
            call_id: call.id,
            name: call.name,
            content,
            is_error: status != ToolStatus::Completed,
        })
    }

    async fn prepare(
        &self,
        tool: &Entry,
        call: &mut ToolCall,
        access: &mut Value,
        cancel: &CancellationToken,
    ) -> Result<(), Finished> {
        let payload = json!({"call_id": call.id, "name": call.name, "input": call.input});
        let mut patched = self
            .plugins
            .run_hooks("tool.before", payload, cancel)
            .await
            .map_err(|reason| message(ToolStatus::Denied, format!("denied: {reason}")))?;
        call.input = patched["input"].take();
        schema::validate(&tool.offer.spec["parameters"], &call.input)
            .map_err(|e| message(ToolStatus::Failed, format!("invalid input: {e}")))?;
        if tool.offer.handlers.contains_key("permission") {
            let described = self
                .plugins
                .invoke(tool, "permission", call.input.clone(), cancel)
                .await;
            let described = described.map_err(|e| message(ToolStatus::Failed, e.message))?;
            if described["kind"].is_string() {
                *access = described;
            }
        }
        let payload =
            || json!({"call_id": call.id, "name": call.name, "input": call.input, "access": access.clone()});
        self.plugins
            .run_hooks_lazy("tool.access", payload, cancel)
            .await
            .map_err(|reason| message(ToolStatus::Denied, format!("denied: {reason}")))?;
        Ok(())
    }

    async fn permit(
        &self,
        call: &ToolCall,
        title: &str,
        access: Value,
        cancel: &CancellationToken,
    ) -> Result<(), Finished> {
        let policy = self
            .plugins
            .slot(Kind::Permissions, &self.plugins.config().slots.permissions);
        let request = json!({"tool": call.name, "input": call.input, "access": access});
        let verdict = match &policy {
            None => Verdict::Ask {
                reason: Some("no permission policy is active".into()),
            },
            Some(policy) => {
                let verdict = self
                    .plugins
                    .invoke(policy, "decide", request.clone(), cancel)
                    .await;
                verdict
                    .and_then(|v| Ok(serde_json::from_value(v)?))
                    .unwrap_or_else(|e| Verdict::Ask {
                        reason: Some(format!("the permission policy failed: {e}")),
                    })
            }
        };
        let denied = |reason: Option<String>, by: &str| {
            let reason = reason
                .filter(|r| !r.is_empty())
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            message(ToolStatus::Denied, format!("denied by {by}{reason}"))
        };
        let reason = match verdict {
            Verdict::Allow => return Ok(()),
            Verdict::Deny { reason } => return Err(denied(reason, "the permission policy")),
            Verdict::Ask { reason } => reason.unwrap_or_default(),
        };
        let approval = Approval {
            id: ApprovalId(format!("call-{}", call.id)),
            call_id: Some(call.id.clone()),
            title: title.into(),
            detail: access["detail"].as_str().unwrap_or_default().into(),
            reason,
            created_at: self
                .hub
                .read(|s| {
                    s.approvals
                        .iter()
                        .find(|a| a.call_id.as_ref() == Some(&call.id))
                        .map(|a| a.created_at)
                })
                .unwrap_or_else(now_ms),
        };
        let waiting = ToolStatus::AwaitingApproval;
        self.hub
            .commit(Event::ToolStatusChanged {
                call_id: call.id.clone(),
                status: waiting,
            })
            .map_err(|error| message(ToolStatus::Failed, error))?;
        let answer = self
            .approvals
            .request(approval, cancel)
            .await
            .map_err(|error| message(ToolStatus::Failed, error))?;
        let answer = answer.ok_or_else(|| message(ToolStatus::Cancelled, "cancelled by the user"))?;
        if let Some(policy) = policy.filter(|p| p.offer.handlers.contains_key("resolved")) {
            let mut resolved = request;
            resolved["decision"] = json!(answer.decision);
            if let Err(e) = self.plugins.invoke(&policy, "resolved", resolved, cancel).await {
                self.hub.notify(
                    &policy.plugin,
                    NoticeLevel::Warning,
                    format!("cannot remember the decision: {e}"),
                );
            }
        }
        match answer.decision {
            Decision::Deny => Err(denied(answer.reason, "the user")),
            Decision::Allow | Decision::AllowAlways => Ok(()),
        }
    }

    async fn execute(&self, tool: &Entry, call: &ToolCall, cancel: &CancellationToken) -> Finished {
        if let Err(error) = self.hub.commit(Event::ToolStatusChanged {
            call_id: call.id.clone(),
            status: ToolStatus::Running,
        }) {
            return message(ToolStatus::Failed, error);
        }
        let args = json!({"input": call.input, "call_id": call.id});
        let output = self.plugins.invoke(tool, "run", args, cancel).await;
        let output = output.and_then(|value| match value {
            Value::Null => Ok(Output::Text(String::new())),
            value => serde_json::from_value(value).map_err(|_| {
                PluginError::new(format!(
                    "{} returned something other than text or content blocks",
                    call.name
                ))
            }),
        });
        let (content, is_error) = match output {
            Ok(Output::Text(text)) => (Content::Text(text), false),
            Ok(Output::Full { content, is_error }) => (content, is_error),
            Err(e) => (Content::Text(e.message), true),
        };
        let content = match content {
            Content::Text(text) if text.is_empty() => vec![Block::Text {
                text: "(no output)".into(),
            }],
            Content::Text(text) => vec![Block::Text { text }],
            Content::Blocks(blocks) => blocks,
        };
        let payload = json!({
            "call_id": call.id, "name": call.name, "input": call.input, "content": content, "is_error": is_error,
        });
        let mut patched = self
            .plugins
            .run_hooks("tool.after", payload, cancel)
            .await
            .unwrap_or_default();
        let content = serde_json::from_value(patched["content"].take()).unwrap_or(content);
        let is_error = patched["is_error"].as_bool().unwrap_or(is_error);
        (
            if is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            },
            content,
        )
    }

    pub fn finish(&self, call_id: &CallId, status: ToolStatus, content: Vec<Block>) -> Result<bool, String> {
        self.outputs.discard(call_id);
        self.hub.commit_if(|s| {
            let open = s.tool(call_id).is_some_and(|run| !run.status.is_finished());
            open.then(|| Event::ToolFinished {
                call_id: call_id.clone(),
                status,
                content,
            })
        })
    }

    pub fn open_calls(&self) -> Vec<ToolCall> {
        self.hub.read(|s| {
            let Some(response) = s.messages.iter().rev().find(|m| m.role == Role::Assistant) else {
                return Vec::new();
            };
            response
                .blocks
                .iter()
                .filter_map(|block| match block {
                    Block::ToolCall { id, name, input }
                        if !s.tool(id).is_some_and(|run| run.status.is_finished()) =>
                    {
                        Some(ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        })
                    }
                    _ => None,
                })
                .collect()
        })
    }

    /// Gives every call without a result one, because providers reject a conversation in which
    /// a call was never answered. Once a process has settled the whole history, only the newest
    /// response can gain unfinished calls: older responses were settled when their turn ended, and
    /// a process restart scans the whole history again.
    pub fn settle_calls(&self, status: ToolStatus, reason: &str) {
        self.settle_scanned_calls(status, reason, None)
    }

    pub fn settle_recent_calls(&self, status: ToolStatus, reason: &str, turn_id: &TurnId) {
        self.settle_scanned_calls(status, reason, Some(turn_id))
    }

    fn settle_scanned_calls(&self, status: ToolStatus, reason: &str, turn_id: Option<&TurnId>) {
        let open: Vec<_> = self.hub.read(|s| {
            let tools = (turn_id.is_none()).then(|| {
                s.tools
                    .iter()
                    .map(|run| (run.call_id.as_str(), run))
                    .collect::<HashMap<_, _>>()
            });
            let start = match turn_id {
                Some(turn_id) => {
                    let response = s
                        .messages
                        .iter()
                        .rposition(|message| message.role == Role::Assistant)
                        .unwrap_or(s.messages.len());
                    let mut current = s.messages.len();
                    while current > 0 && s.messages[current - 1].turn_id.as_ref() == Some(turn_id) {
                        current -= 1;
                    }
                    response.min(current)
                }
                None => 0,
            };
            s.messages[start..]
                .iter()
                .flat_map(|m| &m.blocks)
                .filter_map(|b| match b {
                    Block::ToolCall { id, name, input } => Some((id, name, input)),
                    _ => None,
                })
                .filter(|(id, ..)| {
                    let run = match &tools {
                        Some(tools) => tools.get(id.as_str()).copied(),
                        None => s.tool(id),
                    };
                    !run.is_some_and(|run| run.status.is_finished())
                })
                .map(|(id, name, input)| {
                    let started = match &tools {
                        Some(tools) => tools.contains_key(id.as_str()),
                        None => s.tool(id).is_some(),
                    };
                    let run = ToolRun {
                        call_id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        title: name.clone(),
                        status: ToolStatus::Pending,
                        output: String::new(),
                        content: Vec::new(),
                    };
                    (run, started)
                })
                .collect()
        });
        for (run, started) in open {
            let call_id = run.call_id.clone();
            if !started {
                let _ = self.hub.commit(Event::ToolStarted { run });
            }
            let _ = self.finish(&call_id, status, vec![Block::Text { text: reason.into() }]);
        }
    }
}

fn finish_tool_telemetry(
    telemetry: telemetry::Span,
    status: ToolStatus,
    content: &[Block],
    journal_error: Option<&str>,
) {
    let status_name = serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    let output_chars = content
        .iter()
        .map(|block| match block {
            Block::Text { text } | Block::Thinking { text, .. } => telemetry::utf16_len(text),
            Block::ToolCall { input, .. } => {
                serde_json::to_string(input).map_or(0, |input| telemetry::utf16_len(&input))
            }
            Block::Image { .. } => 0,
        })
        .sum::<usize>();
    let end = telemetry::attrs(json!({
        "status": status_name,
        "output.chars": output_chars,
    }));
    let status = if let Some(message) = journal_error {
        telemetry::SpanStatus::Error {
            error: Some(telemetry::ErrorStatus {
                name: "journal_error".into(),
                message: message.chars().take(500).collect(),
            }),
        }
    } else if matches!(status, ToolStatus::Failed | ToolStatus::Interrupted) {
        telemetry::SpanStatus::Error {
            error: Some(telemetry::ErrorStatus {
                name: "tool_error".into(),
                message: format!("the tool finished as {status_name}"),
            }),
        }
    } else {
        telemetry::SpanStatus::Ok
    };
    telemetry.finish(end, status);
}

#[cfg(test)]
mod tests {
    use super::ToolCall;
    use serde_json::json;

    #[test]
    fn open_calls_keep_their_block_type() {
        let call = ToolCall {
            id: "c".into(),
            name: "read".into(),
            input: json!({"path": "f"}),
        };
        assert_eq!(
            serde_json::to_value(call).unwrap(),
            json!({"type": "tool_call", "id": "c", "name": "read", "input": {"path": "f"}})
        );
    }
}
