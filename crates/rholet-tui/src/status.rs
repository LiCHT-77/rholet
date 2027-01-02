use base64::{Engine, engine::general_purpose::STANDARD};
use rholet_protocol::{SessionState, SessionStatus, Snapshot, ToolStatus, TurnOutcome};
use std::io::{self, Stdout, Write};

const APP: &str = "rholet";
const MAX_MESSAGE_BYTES: usize = 2048;

/// Reports the agent state to terminals that implement the Program Status Protocol (OSC 7501).
pub struct ProgramStatus<W = Stdout> {
    reported: Option<String>,
    output: W,
}

impl ProgramStatus {
    pub fn new() -> Self {
        Self::with_output(io::stdout())
    }
}

impl<W: Write> ProgramStatus<W> {
    fn with_output(output: W) -> Self {
        Self {
            reported: None,
            output,
        }
    }

    pub fn report(&mut self, snapshot: &Snapshot) {
        self.send(report_body(snapshot));
    }

    pub fn report_stopped(&mut self) {
        self.send(body("idle", None, Some("session stopped")));
    }

    fn send(&mut self, body: String) {
        if self.reported.as_ref() == Some(&body) {
            return;
        }
        self.write(&sequence(&body));
        self.reported = Some(body);
    }

    pub fn clear(&mut self) {
        if self.reported.take().is_some() {
            self.write(&sequence("state=clear"));
        }
    }

    fn write(&mut self, sequence: &str) {
        let _ = self.output.write_all(sequence.as_bytes());
        let _ = self.output.flush();
    }
}

fn sequence(body: &str) -> String {
    // BEL is a valid ST for OSC 7501. It also avoids old Konsole versions losing
    // the two-byte ST once a long OSC fills their fixed token buffer.
    format!("\x1b]7501;{body}\x07")
}

fn report_body(snapshot: &Snapshot) -> String {
    let state = &snapshot.state;
    match snapshot.status {
        SessionStatus::WaitingApproval => {
            let message = state
                .approvals
                .first()
                .map(|approval| approval.title.as_str())
                .unwrap_or("approval required");
            body("blocked", Some(("kind", "permission")), Some(message))
        }
        SessionStatus::WaitingInput => {
            let message = state
                .elicitations
                .first()
                .map(|elicitation| elicitation.message.as_str())
                .unwrap_or("input required");
            body("blocked", Some(("kind", "question")), Some(message))
        }
        SessionStatus::Running => body("working", None, Some(&working_message(state))),
        SessionStatus::Failed => body(
            "error",
            None,
            Some(state.persistence_error.as_deref().unwrap_or("session failed")),
        ),
        SessionStatus::Idle => idle_body(state),
        SessionStatus::Stopped => body("idle", None, Some("session stopped")),
    }
}

fn idle_body(state: &SessionState) -> String {
    match state.last_outcome.as_ref() {
        Some(TurnOutcome::Completed) => body("done", None, final_message(state).as_deref()),
        Some(TurnOutcome::Incomplete { reason }) => {
            body("done", None, Some(&format!("incomplete: {reason}")))
        }
        Some(TurnOutcome::Failed { error }) => body("error", None, Some(error)),
        Some(TurnOutcome::Cancelled | TurnOutcome::Interrupted) | None => body("idle", None, None),
    }
}

fn working_message(state: &SessionState) -> String {
    state
        .tools
        .iter()
        .rev()
        .find(|run| {
            matches!(
                run.status,
                ToolStatus::Pending | ToolStatus::AwaitingApproval | ToolStatus::Running
            )
        })
        .map(|run| run.title.clone())
        .or_else(|| state.title().map(str::to_owned))
        .unwrap_or_else(|| "working".into())
}

fn final_message(state: &SessionState) -> Option<String> {
    let text = match &state.last_turn {
        Some(turn) => state.final_text_for_turn(turn),
        None => state.final_text(),
    }?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn body(state: &str, extra: Option<(&str, &str)>, message: Option<&str>) -> String {
    let mut body = format!("state={state}:app={APP}");
    if let Some((key, value)) = extra {
        body.push_str(&format!(":{key}={value}"));
    }
    if let Some(message) = message {
        let message = single_line(message, MAX_MESSAGE_BYTES);
        if !message.is_empty() {
            body.push_str(":msg=");
            body.push_str(&STANDARD.encode(message));
        }
    }
    body
}

fn single_line(text: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::{MAX_MESSAGE_BYTES, ProgramStatus, body, report_body, sequence, single_line};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use rholet_protocol::{
        Approval, Block, ChatMessage, Elicitation, ElicitationMode, MessageId, Role, SessionMeta,
        SessionState, SessionStatus, Snapshot, ToolRun, ToolStatus, TurnOutcome,
    };
    use std::mem;

    fn snapshot(status: SessionStatus) -> Snapshot {
        Snapshot {
            seq: 0,
            status,
            state: SessionState::new(SessionMeta {
                id: "s".into(),
                cwd: "/work".into(),
                created_at: 0,
                title: None,
                model: None,
                effort: None,
                model_from_config: None,
                effort_from_config: None,
                parent: None,
                depth: 0,
            }),
            has_history: false,
            history_before: None,
        }
    }

    fn decode_message(body: &str) -> String {
        let encoded = body.rsplit_once(":msg=").unwrap().1;
        let bytes = STANDARD.decode(encoded).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn running_reports_working_with_the_current_tool() {
        let mut snapshot = snapshot(SessionStatus::Running);
        snapshot.state.tools.push(ToolRun {
            call_id: "call".into(),
            name: "bash".into(),
            input: serde_json::json!({}),
            title: "run tests".into(),
            status: ToolStatus::Running,
            output: String::new(),
            content: Vec::new(),
        });
        let body = report_body(&snapshot);
        assert!(body.starts_with("state=working:app=rholet:msg="));
        assert_eq!(decode_message(&body), "run tests");
    }

    #[test]
    fn approval_reports_blocked_permission() {
        let mut snapshot = snapshot(SessionStatus::WaitingApproval);
        snapshot.state.approvals.push(Approval {
            id: "approval".into(),
            call_id: None,
            title: "run cargo test".into(),
            detail: String::new(),
            reason: String::new(),
            created_at: 0,
        });
        let body = report_body(&snapshot);
        assert!(body.starts_with("state=blocked:app=rholet:kind=permission:msg="));
        assert_eq!(decode_message(&body), "run cargo test");
    }

    #[test]
    fn elicitation_reports_blocked_question() {
        let mut snapshot = snapshot(SessionStatus::WaitingInput);
        snapshot.state.elicitations.push(Elicitation {
            id: "elicitation".into(),
            call_id: None,
            message: "which branch?".into(),
            mode: ElicitationMode::Form {
                requested_schema: serde_json::json!({}),
            },
            created_at: 0,
        });
        let body = report_body(&snapshot);
        assert!(body.starts_with("state=blocked:app=rholet:kind=question:msg="));
        assert_eq!(decode_message(&body), "which branch?");
    }

    #[test]
    fn a_completed_turn_reports_done_with_the_answer() {
        let mut snapshot = snapshot(SessionStatus::Idle);
        snapshot.state.last_outcome = Some(TurnOutcome::Completed);
        snapshot.state.messages.push(ChatMessage {
            id: MessageId::from("message"),
            role: Role::Assistant,
            blocks: vec![Block::Text {
                text: "first line\nsecond line".into(),
            }],
            created_at: 0,
            prompt_id: None,
            turn_id: None,
            model: None,
            usage: None,
            stop_reason: None,
        });
        let body = report_body(&snapshot);
        assert!(body.starts_with("state=done:app=rholet:msg="));
        assert_eq!(decode_message(&body), "first line second line");
    }

    #[test]
    fn interruption_reports_idle_and_failure_reports_error() {
        let mut snapshot = snapshot(SessionStatus::Idle);
        snapshot.state.last_outcome = Some(TurnOutcome::Interrupted);
        assert_eq!(report_body(&snapshot), "state=idle:app=rholet");

        snapshot.state.last_outcome = Some(TurnOutcome::Failed {
            error: "provider failed".into(),
        });
        let body = report_body(&snapshot);
        assert!(body.starts_with("state=error:app=rholet:msg="));
        assert_eq!(decode_message(&body), "provider failed");
    }

    #[test]
    fn messages_are_single_line_and_bounded() {
        assert_eq!(single_line("a\n\tb\u{7f}c", 32), "a  b c");
        let long = single_line(&"あ".repeat(1000), MAX_MESSAGE_BYTES);
        assert!(long.len() <= MAX_MESSAGE_BYTES);
        assert_eq!(long.chars().count(), 682);
    }

    #[test]
    fn reports_end_with_bel_so_long_messages_do_not_confuse_old_konsole() {
        let long = sequence(&body("done", None, Some(&"a very long result ".repeat(30))));
        assert!(long.len() > 512);
        assert!(long.ends_with('\x07'));
        assert!(!long.ends_with("\x1b\\"));
    }

    #[test]
    fn a_state_is_reported_once_and_cleared_once() {
        let mut status = ProgramStatus::with_output(Vec::new());
        let mut written = |act: &dyn Fn(&mut ProgramStatus<Vec<u8>>)| {
            act(&mut status);
            String::from_utf8(mem::take(&mut status.output)).unwrap()
        };
        let idle = snapshot(SessionStatus::Idle);
        assert_eq!(written(&|s| s.clear()), "");
        assert_eq!(
            written(&|s| s.report(&idle)),
            "\x1b]7501;state=idle:app=rholet\x07"
        );
        assert_eq!(written(&|s| s.report(&idle)), "");
        assert_eq!(
            written(&|s| s.report_stopped()),
            "\x1b]7501;state=idle:app=rholet:msg=c2Vzc2lvbiBzdG9wcGVk\x07"
        );
        assert_eq!(written(&|s| s.clear()), "\x1b]7501;state=clear\x07");
        assert_eq!(written(&|s| s.clear()), "");
        assert_eq!(
            written(&|s| s.report(&idle)),
            "\x1b]7501;state=idle:app=rholet\x07"
        );
    }

    #[test]
    fn a_message_may_use_every_allowed_byte() {
        assert_eq!(single_line("abcd", 4), "abcd");
        assert_eq!(single_line("abcde", 4), "abcd");
    }
}
