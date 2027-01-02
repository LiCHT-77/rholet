use crate::browser;
use crate::connection;
use crate::editor;
use crate::form;
use crate::row;
use crate::text;
use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use rholet_client::{Live, RpcClient};
use rholet_protocol::{
    Approval, ApprovalId, Decision, Elicitation, ElicitationAction, ElicitationMode, Event as SessionEvent,
    EventEnvelope, HistoryPage, MessageId, Notice, NoticeId, NoticeLevel, SessionId, SessionStatus,
    SessionSummary, Snapshot,
    method::{CommandInfo, ElicitationParams, session as methods},
    now_ms,
};
use serde_json::json;
use std::{
    collections::HashSet,
    io::{self, Write},
    mem,
    process::{Command, Stdio},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const WHEEL: usize = 3;
const MIN_APPROVAL_AGE_MS: u64 = 300;
const MAX_LOCAL_NOTICES: usize = 200;
const EFFORT_ROTATION: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const ANTHROPIC_EFFORT_ROTATION: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

fn effort_rotation(model: Option<&str>) -> &'static [&'static str] {
    match model.and_then(|model| model.split_once('/').map(|(provider, _)| provider)) {
        Some("anthropic") => &ANTHROPIC_EFFORT_ROTATION,
        _ => &EFFORT_ROTATION,
    }
}

fn next_effort(model: Option<&str>, current: Option<&str>) -> &'static str {
    let rotation = effort_rotation(model);
    let index = current
        .filter(|effort| *effort != "default")
        .and_then(|effort| rotation.iter().position(|candidate| *candidate == effort));
    rotation[index.map_or(0, |index| (index + 1) % rotation.len())]
}

pub const APPROVAL_OPTIONS: [(&str, Decision); 3] = [
    ("Allow once", Decision::Allow),
    ("Always allow", Decision::AllowAlways),
    ("Deny", Decision::Deny),
];

fn copy_column(copy: &text::CopyText, visual_column: usize) -> usize {
    let generated_width = copy.prefix_width.saturating_sub(copy.copied_prefix_width);
    let in_copied_prefix = visual_column.min(copy.copied_prefix_width);
    in_copied_prefix.max(visual_column.saturating_sub(generated_width))
}

fn slice_copy(copy: &text::CopyText, from_column: usize, to_column: usize) -> String {
    let from = copy_column(copy, from_column);
    let to = copy_column(copy, to_column);
    if to <= from {
        return String::new();
    }
    let mut column = 0;
    let mut out = String::new();
    for grapheme in copy.text.graphemes(true) {
        let width = grapheme.width();
        let next = column + width;
        if next > from && column < to {
            out.push_str(grapheme);
        }
        column = next;
    }
    out
}

fn copy_command(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    written && child.wait().is_ok_and(|status| status.success())
}

#[cfg(target_os = "macos")]
const CLIPBOARD_COMMANDS: &[(&str, &[&str])] = &[("pbcopy", &[])];
#[cfg(target_os = "linux")]
const CLIPBOARD_COMMANDS: &[(&str, &[&str])] = &[
    ("wl-copy", &[]),
    ("xclip", &["-selection", "clipboard"]),
    ("xsel", &["--clipboard", "--input"]),
];
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const CLIPBOARD_COMMANDS: &[(&str, &[&str])] = &[];

pub enum CopyOutcome {
    Clipboard,
    TerminalUnconfirmed,
    Unavailable,
}

fn send_to_terminal_clipboard(mut terminal: impl Write, text: &str) -> bool {
    let encoded = STANDARD.encode(text);
    write!(terminal, "\x1b]52;c;{encoded}\x07").is_ok() && terminal.flush().is_ok()
}

fn copy_to_clipboard(text: &str) -> CopyOutcome {
    let osc_sent = send_to_terminal_clipboard(io::stdout().lock(), text);
    let copied = CLIPBOARD_COMMANDS
        .iter()
        .any(|(program, args)| copy_command(program, args, text));

    if copied {
        CopyOutcome::Clipboard
    } else if osc_sent {
        CopyOutcome::TerminalUnconfirmed
    } else {
        CopyOutcome::Unavailable
    }
}

pub enum Link {
    Up(RpcClient),
    Down(String),
    Stopped,
}

pub enum Overlay {
    Help {
        scroll: usize,
    },
    Sessions {
        list: Vec<SessionSummary>,
        selected: usize,
    },
    Models {
        list: Vec<String>,
        query: String,
        selected: usize,
        loading: bool,
    },
}

pub(crate) fn filtered_models<'a>(list: &'a [String], query: &str) -> Vec<&'a str> {
    if query.is_empty() {
        return list.iter().map(String::as_str).collect();
    }
    let needle = query.to_lowercase();
    list.iter()
        .map(String::as_str)
        .filter(|model| model.to_lowercase().contains(&needle))
        .collect()
}

fn merge_models(current: Option<&str>, fetched: Vec<String>) -> Vec<String> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for model in fetched {
        if seen.insert(model.clone()) {
            models.push(model);
        }
    }
    if let Some(current) = current
        && seen.insert(current.to_owned())
    {
        models.insert(0, current.to_owned());
    }
    models
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
}

impl Selection {
    fn at(row: usize, column: usize) -> Self {
        Self {
            anchor: (row, column),
            head: (row, column),
        }
    }

    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

pub struct App {
    pub connection: connection::Connection,
    pub live: Option<Live>,
    pub link: Link,
    pub editor: editor::Editor,
    pub overlay: Option<Overlay>,
    pub local: Vec<Notice>,
    pub commands: Vec<CommandInfo>,
    selected_suggestion: usize,
    suggestion_filter: Option<String>,
    command_completion: Option<String>,
    pub scroll: usize,
    pub height: usize,
    pub width: usize,
    pub has_history: bool,
    pub history_before: Option<MessageId>,
    history_loading: bool,
    pub(crate) wants_history: bool,
    pub(crate) history_scroll_extra: usize,
    history_generation: u64,
    pub expanded: bool,
    pub frame: usize,
    pub quit: bool,
    pub cache: row::Cache,
    pub copy_rows: Vec<Option<text::CopyText>>,
    pub selection: Option<Selection>,
    pub copy_status: Option<String>,
    pub approval_seen: Option<(ApprovalId, u64)>,
    pub approval_choice: usize,
    pub approval_detail_hidden: bool,
    pub approval_context_hidden: bool,
    pub approval_interactive: bool,
    approval_command_input: bool,
    pub form_interactive: bool,
    pub form_incomplete: bool,
    pub elicitation_form: Option<form::Form>,
    pub open_browser: fn(&str) -> bool,
    pub copy: fn(&str) -> CopyOutcome,
    creating_session: bool,
}

impl App {
    pub fn new(connection: connection::Connection) -> Self {
        Self {
            connection,
            live: None,
            link: Link::Down("connecting".into()),
            editor: editor::Editor::default(),
            overlay: None,
            local: Vec::new(),
            commands: Vec::new(),
            selected_suggestion: 0,
            suggestion_filter: None,
            command_completion: None,
            scroll: 0,
            height: 0,
            width: 0,
            has_history: false,
            history_before: None,
            history_loading: false,
            wants_history: false,
            history_scroll_extra: 0,
            history_generation: 0,
            expanded: false,
            frame: 0,
            quit: false,
            cache: row::Cache::default(),
            copy_rows: Vec::new(),
            selection: None,
            copy_status: None,
            approval_seen: None,
            approval_choice: 0,
            approval_detail_hidden: false,
            approval_context_hidden: false,
            approval_interactive: false,
            approval_command_input: false,
            form_interactive: false,
            form_incomplete: false,
            elicitation_form: None,
            open_browser: browser::open_browser,
            copy: copy_to_clipboard,
            creating_session: false,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|l| l.0.status == SessionStatus::Running)
    }

    pub fn tick(&mut self) {
        self.frame += 1;
    }

    pub fn approval(&self) -> Option<&Approval> {
        if !matches!(&self.link, Link::Up(_)) {
            return None;
        }
        self.live.as_ref()?.0.state.approvals.first()
    }

    pub fn elicitation(&self) -> Option<&Elicitation> {
        if self.approval().is_some() || !matches!(&self.link, Link::Up(_)) {
            return None;
        }
        self.live.as_ref()?.0.state.elicitations.first()
    }

    fn say(&mut self, level: NoticeLevel, text: String) {
        if self.local.len() == MAX_LOCAL_NOTICES {
            self.local.remove(0);
        }
        self.local.push(Notice {
            id: NoticeId::generate(),
            level,
            source: "rh".into(),
            text,
            created_at: now_ms(),
        });
        self.scroll = 0;
        self.wants_history = false;
        self.history_scroll_extra = 0;
    }

    pub fn on_message(&mut self, message: connection::Message) {
        match message {
            connection::Message::Snapshot(snapshot, rpc) => self.on_snapshot(*snapshot, rpc),
            connection::Message::Event(event) => self.on_event(&event),
            connection::Message::History { generation, page } => self.on_history(generation, *page),
            connection::Message::HistoryFailed { generation, error } => {
                self.on_history_failed(generation, error);
            }
            connection::Message::Disconnected(reason) => self.link = Link::Down(reason),
            connection::Message::Stopped => self.link = Link::Stopped,
            connection::Message::Shutdown => self.quit = true,
            connection::Message::Sessions(list) => {
                self.overlay = Some(Overlay::Sessions { list, selected: 0 })
            }
            connection::Message::Created(session) => {
                self.creating_session = false;
                self.switch(session);
                self.say(NoticeLevel::Info, "started a new session".into());
            }
            connection::Message::CreateFailed(error) => {
                self.creating_session = false;
                self.say(NoticeLevel::Error, error);
            }
            connection::Message::Commands(commands) => self.commands = commands,
            connection::Message::Models(models) => self.on_models(models),
            connection::Message::Output(text) => self.say(NoticeLevel::Info, text),
            connection::Message::Error(text) => self.say(NoticeLevel::Error, text),
        }
        self.follow_requests();
    }

    fn on_history_failed(&mut self, generation: u64, error: String) {
        if generation == self.history_generation {
            self.history_loading = false;
            self.say(NoticeLevel::Error, error);
        }
    }

    fn on_snapshot(&mut self, snapshot: Snapshot, rpc: RpcClient) {
        if snapshot.state.meta.id != self.connection.session {
            return;
        }
        self.history_generation += 1;
        self.has_history = snapshot.has_history;
        self.history_before = snapshot.history_before.clone();
        self.history_loading = false;
        self.wants_history = false;
        self.history_scroll_extra = 0;
        self.live = Some(Live(snapshot));
        self.connection.list_commands(&rpc);
        self.link = Link::Up(rpc);
    }

    fn on_event(&mut self, event: &EventEnvelope) {
        if let Some(live) = &mut self.live {
            live.apply(event);
        }
        if matches!(event.event, SessionEvent::CommandsChanged)
            && let Link::Up(rpc) = &self.link
        {
            self.connection.list_commands(rpc);
        }
    }

    fn on_history(&mut self, generation: u64, page: HistoryPage) {
        if generation != self.history_generation {
            return;
        }
        self.history_loading = false;
        let Some(live) = &mut self.live else { return };
        let state = &mut live.0.state;
        let known: HashSet<_> = state.messages.iter().map(|m| m.id.clone()).collect();
        let messages: Vec<_> = page
            .messages
            .into_iter()
            .filter(|message| !known.contains(&message.id))
            .collect();
        let known_tools: HashSet<_> = state.tools.iter().map(|run| run.call_id.clone()).collect();
        for run in page.tools {
            if !known_tools.contains(&run.call_id) {
                state.tools.push(run);
            }
        }
        let mut older = messages;
        older.extend(mem::take(&mut state.messages));
        state.messages = older;
        self.scroll += mem::take(&mut self.history_scroll_extra);
        self.has_history = page.has_more;
        self.history_before = page.next_before;
    }

    fn on_models(&mut self, models: Vec<String>) {
        let current = self.live.as_ref().and_then(|l| l.0.state.meta.model.clone());
        if let Some(Overlay::Models {
            list,
            query,
            selected,
            loading,
        }) = &mut self.overlay
        {
            *list = merge_models(current.as_deref(), models);
            *loading = false;
            let visible = filtered_models(list, query);
            if query.is_empty() {
                *selected = current
                    .as_deref()
                    .and_then(|cur| visible.iter().position(|m| *m == cur))
                    .unwrap_or(0);
            } else {
                *selected = (*selected).min(visible.len().saturating_sub(1));
            }
        }
    }

    /// Keeps what answers an approval or an elicitation in step with the one that waits first.
    fn follow_requests(&mut self) {
        let shown = self.approval().map(|a| a.id.clone());
        if shown.is_none() {
            self.approval_command_input = false;
        }
        if self.approval_seen.as_ref().map(|(id, _)| id) != shown.as_ref() {
            self.approval_seen = shown.map(|id| (id, now_ms()));
            self.approval_choice = 0;
        }
        let asked = self.live.as_ref().and_then(|l| l.0.state.elicitations.first());
        if self.elicitation_form.as_ref().map(|form| &form.id) != asked.map(|elicitation| &elicitation.id) {
            self.elicitation_form = asked.map(form::Form::new);
        }
    }

    pub fn on_terminal(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(text) => self.paste(&text),
            Event::Mouse(mouse) => self.on_mouse(mouse),
            _ => {}
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some(Overlay::Models { query, selected, .. }) = &mut self.overlay {
            query.push_str(text.trim_matches(['\r', '\n']));
            *selected = 0;
        } else if self.elicitation().is_some() {
            if let Some(editor) = self.elicitation_form.as_mut().and_then(form::Form::focused_text) {
                editor.insert(text);
            }
        } else if self.approval().is_none() {
            self.editor.insert(text);
            self.sync_suggestion_selection();
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_up(WHEEL),
            MouseEventKind::ScrollDown => self.scroll_down(WHEEL),
            MouseEventKind::Down(MouseButton::Left) => {
                if self.overlay.is_none() && (mouse.row as usize) < self.height {
                    self.selection = Some(Selection::at(mouse.row as usize, mouse.column as usize));
                    self.copy_status = None;
                } else {
                    self.selection = None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let point = self.mouse_point(mouse.row, mouse.column);
                if let Some(selection) = &mut self.selection {
                    selection.head = point;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let point = self.mouse_point(mouse.row, mouse.column);
                if let Some(selection) = &mut self.selection {
                    selection.head = point;
                }
                self.finish_selection();
            }
            _ => {}
        }
    }

    fn mouse_point(&self, row: u16, column: u16) -> (usize, usize) {
        (
            (row as usize).min(self.height.saturating_sub(1)),
            (column as usize).min(self.width.saturating_sub(1)),
        )
    }

    fn finish_selection(&mut self) {
        let text = self.selected_text();
        let Some(selection) = self.selection.take() else {
            return;
        };
        if selection.anchor == selection.head || text.is_empty() {
            return;
        }
        let characters = text.chars().count();
        self.copy_status = Some(match (self.copy)(&text) {
            CopyOutcome::Clipboard => format!("copied {characters} characters"),
            CopyOutcome::TerminalUnconfirmed => {
                format!("sent {characters} characters; terminal clipboard support is unknown")
            }
            CopyOutcome::Unavailable => "clipboard is unavailable".into(),
        });
    }

    pub fn selected_text(&self) -> String {
        let Some(selection) = self.selection else {
            return String::new();
        };
        let ((start_row, start_column), (end_row, end_column)) = selection.ordered();
        let Some(last_row) = self.copy_rows.len().checked_sub(1) else {
            return String::new();
        };
        let end_column = if end_row > last_row {
            usize::MAX
        } else {
            end_column
        };
        let end_row = end_row.min(last_row);
        if start_row > end_row {
            return String::new();
        }
        let mut out = String::new();
        for row in start_row..=end_row {
            let copy = self.copy_rows.get(row).and_then(Option::as_ref);
            if row > start_row {
                match copy {
                    Some(copy) if copy.continuation => out.push_str(&copy.leading),
                    _ => out.push('\n'),
                }
            }
            let Some(copy) = copy else { continue };
            let from = if row == start_row { start_column } else { 0 };
            let to = if row == end_row {
                end_column.saturating_add(1)
            } else {
                usize::MAX
            };
            out.push_str(&slice_copy(copy, from, to));
        }
        out
    }

    fn call(&mut self, method: &'static str, params: serde_json::Value) {
        match &self.link {
            Link::Up(rpc) => self.connection.call(rpc, method, params),
            _ => self.say(NoticeLevel::Error, "not connected to the session".into()),
        }
    }

    pub fn scroll_up(&mut self, amount: usize) {
        self.scroll += amount;
        self.wants_history = true;
    }

    pub fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_sub(amount);
        self.history_scroll_extra = self.history_scroll_extra.saturating_sub(amount);
        if self.scroll == 0 {
            self.wants_history = false;
            self.history_scroll_extra = 0;
        }
    }

    pub fn request_history(&mut self) {
        if !self.has_history || self.history_loading {
            return;
        }
        let (Some(before), Link::Up(rpc)) = (self.history_before.clone(), &self.link) else {
            return;
        };
        self.history_loading = true;
        self.connection.load_history(rpc, before, self.history_generation);
    }

    fn respond_elicitation(&mut self, action: ElicitationAction) {
        let Some(form) = self.elicitation_form.take() else {
            return;
        };
        if let Ok(params) = serde_json::to_value(ElicitationParams {
            elicitation_id: form.id,
            action,
        }) {
            self.call(methods::ELICITATION_RESPOND, params);
        }
    }

    fn key_in_elicitation(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
            let answer = self
                .elicitation_form
                .as_mut()
                .filter(|_| self.form_interactive)
                .and_then(form::Form::focused_text)
                .filter(|editor| !editor.is_empty());
            match answer {
                None => self.quit = true,
                Some(editor) if key.code == KeyCode::Char('c') => editor.clear(),
                Some(editor) => editor.delete(),
            }
            return;
        }
        if self.common_key(key) {
            return;
        }
        if !self.form_interactive {
            if key.code == KeyCode::Esc {
                self.cancel_turn();
            }
            return;
        }
        if let Some(form) = &mut self.elicitation_form {
            let action = form.key(key);
            self.on_form_key(action);
        }
    }

    fn on_form_key(&mut self, key: form::FormKey) {
        let Some(form) = &mut self.elicitation_form else {
            return;
        };
        match key {
            form::FormKey::Submit | form::FormKey::Open if self.form_incomplete => {
                form.error = Some(match form.mode {
                    ElicitationMode::Url { .. } => "Address hidden: widen the terminal or decline.".into(),
                    ElicitationMode::Form { .. } => "Form hidden: widen the terminal or decline.".into(),
                });
            }
            form::FormKey::Submit => match form.submission() {
                Ok(action) => self.respond_elicitation(action),
                Err(error) => form.error = Some(error),
            },
            form::FormKey::Open => {
                let ElicitationMode::Url { url } = &form.mode else {
                    return;
                };
                if (self.open_browser)(url) {
                    self.respond_elicitation(ElicitationAction::Accept { content: None });
                } else {
                    form.error = Some("No browser could be started here. Open the address yourself.".into());
                }
            }
            form::FormKey::Decline => self.respond_elicitation(ElicitationAction::Decline),
            form::FormKey::Cancel => self.respond_elicitation(ElicitationAction::Cancel),
            form::FormKey::Handled | form::FormKey::Ignored => {}
        }
    }

    fn respond(&mut self, decision: Decision) {
        let Some((id, seen)) = self.approval_seen.clone() else {
            return;
        };
        if now_ms().saturating_sub(seen) >= MIN_APPROVAL_AGE_MS {
            self.call(
                methods::APPROVAL_RESPOND,
                json!({"approval_id": id, "decision": decision}),
            );
        }
    }

    fn selected_decision(&self) -> Decision {
        APPROVAL_OPTIONS
            .get(self.approval_choice)
            .map_or(Decision::Allow, |(_, decision)| *decision)
    }

    fn move_approval_choice(&mut self, direction: isize) {
        self.approval_choice =
            (self.approval_choice as isize + direction).rem_euclid(APPROVAL_OPTIONS.len() as isize) as usize;
    }

    fn approval_key_choice(c: char) -> Option<usize> {
        if let Some(index) = c.to_digit(10).and_then(|n| n.checked_sub(1))
            && (index as usize) < APPROVAL_OPTIONS.len()
        {
            return Some(index as usize);
        }
        match c.to_ascii_lowercase() {
            'y' => Some(0),
            'a' => Some(1),
            'n' => Some(2),
            _ => None,
        }
    }

    fn take_input(&mut self) -> String {
        self.approval_command_input = false;
        self.command_completion = None;
        let text = self.editor.take();
        self.scroll = 0;
        self.wants_history = false;
        self.history_scroll_extra = 0;
        text
    }

    fn shutdown_and_quit(&mut self) {
        match &self.link {
            Link::Up(rpc) => self.connection.shutdown(rpc),
            Link::Stopped => self.quit = true,
            Link::Down(_) => self.say(NoticeLevel::Error, "not connected to the session".into()),
        }
    }

    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        if self.creating_session {
            return self.say(
                NoticeLevel::Info,
                "creating a new session; wait before sending".into(),
            );
        }
        let server_command = self.command_completion.as_deref() == Some(self.editor.text());
        let command = self.editor.text().trim().to_owned();
        match (server_command, command.as_str()) {
            (false, "/quit") => {
                self.take_input();
                self.shutdown_and_quit();
            }
            (false, "/suspend") => {
                self.take_input();
                self.quit = true;
            }
            (false, "/keys") => {
                self.take_input();
                self.overlay = Some(Overlay::Help { scroll: 0 });
            }
            (false, "/sessions") => {
                self.take_input();
                self.connection.list_sessions();
            }
            (false, "/reload") => {
                self.take_input();
                match &self.link {
                    Link::Up(rpc) => self.connection.reload_config(rpc),
                    _ => self.say(NoticeLevel::Error, "not connected to the session".into()),
                }
            }
            (_, "/model") => {
                self.take_input();
                self.open_models();
            }
            (false, "/new") => {
                self.take_input();
                if let Some(live) = &self.live {
                    let meta = &live.0.state.meta;
                    self.creating_session = true;
                    self.connection.create_session(
                        meta.cwd.clone(),
                        meta.model.clone(),
                        meta.effort.clone(),
                        meta.model_from_config,
                        meta.effort_from_config,
                    );
                } else {
                    self.say(NoticeLevel::Error, "not connected to the session".into());
                }
            }
            _ => {
                if !matches!(&self.link, Link::Up(_)) {
                    return self.say(NoticeLevel::Error, "not connected to the session".into());
                }
                let text = self.take_input();
                self.call(methods::PROMPT, json!({"text": text}));
            }
        }
    }

    fn open_models(&mut self) {
        let Link::Up(rpc) = &self.link else {
            return self.say(NoticeLevel::Error, "not connected to the session".into());
        };
        let current = self.live.as_ref().and_then(|l| l.0.state.meta.model.clone());
        self.overlay = Some(Overlay::Models {
            list: current.into_iter().collect(),
            query: String::new(),
            selected: 0,
            loading: true,
        });
        self.connection.list_models(rpc);
    }

    fn set_model(&mut self, model: String) {
        match &self.link {
            Link::Up(rpc) => self.connection.set_model(rpc, model),
            _ => self.say(NoticeLevel::Error, "not connected to the session".into()),
        }
    }

    fn switch(&mut self, session: SessionId) {
        self.connection.switch(session);
        self.live = None;
        self.link = Link::Down("connecting".into());
        self.local.clear();
        self.cache = row::Cache::default();
        self.scroll = 0;
        self.elicitation_form = None;
    }

    fn on_overlay_key(&mut self, key: KeyEvent) {
        match &mut self.overlay {
            Some(Overlay::Help { scroll }) => match key.code {
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                _ => self.overlay = None,
            },
            Some(Overlay::Models { .. }) => self.key_in_models(key),
            Some(Overlay::Sessions { .. }) => self.key_in_sessions(key),
            None => {}
        }
    }

    fn key_in_models(&mut self, key: KeyEvent) {
        let Some(Overlay::Models {
            list,
            query,
            selected,
            ..
        }) = &mut self.overlay
        else {
            return;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => {
                let len = filtered_models(list, query).len();
                *selected = (*selected + 1).min(len.saturating_sub(1));
            }
            KeyCode::Enter => {
                let chosen = filtered_models(list, query)
                    .get(*selected)
                    .map(|model| (*model).to_owned());
                self.overlay = None;
                if let Some(model) = chosen {
                    self.set_model(model);
                }
            }
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char('c') if control => self.overlay = None,
            KeyCode::Char('u') if control => {
                query.clear();
                *selected = 0;
            }
            KeyCode::Backspace => {
                query.pop();
                *selected = 0;
            }
            KeyCode::Char(c) if !control => {
                query.push(c);
                *selected = 0;
            }
            _ => {}
        }
    }

    fn key_in_sessions(&mut self, key: KeyEvent) {
        let Some(Overlay::Sessions { list, selected }) = &mut self.overlay else {
            return;
        };
        match key.code {
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(list.len().saturating_sub(1)),
            KeyCode::Enter => {
                let chosen = list.get(*selected).map(|s| s.meta.id.clone());
                self.overlay = None;
                if let Some(id) = chosen {
                    self.switch(id);
                }
            }
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.overlay = None,
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if self.overlay.is_some() {
            return self.on_overlay_key(key);
        }
        if self.approval().is_some() {
            self.key_in_approval(key);
        } else if self.elicitation().is_some() {
            return self.key_in_elicitation(key);
        } else {
            self.key_in_composer(key);
        }
        self.sync_suggestion_selection();
    }

    /// Keys that mean the same whatever waits for an answer. Returns whether the key was one of them.
    fn common_key(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'd') if control && self.editor.is_empty() => self.quit = true,
            KeyCode::Char('o') if control => self.expanded = !self.expanded,
            KeyCode::PageUp => self.scroll_up(self.height),
            KeyCode::PageDown => self.scroll_down(self.height),
            KeyCode::F(1) => self.overlay = Some(Overlay::Help { scroll: 0 }),
            _ => return false,
        }
        true
    }

    fn cancel_turn(&mut self) {
        if self.live.as_ref().is_some_and(|l| l.0.state.turn.is_some()) {
            self.call(methods::CANCEL, json!({}));
        }
    }

    fn key_in_approval(&mut self, key: KeyEvent) {
        if self.key_in_approval_command(key) || self.common_key(key) {
            return;
        }
        match key.code {
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(choice) = Self::approval_key_choice(c) {
                    self.approval_choice = choice;
                }
            }
            KeyCode::Up | KeyCode::Left => self.move_approval_choice(-1),
            KeyCode::Down | KeyCode::Right => self.move_approval_choice(1),
            KeyCode::Enter if key.modifiers.is_empty() && self.approval_interactive => {
                let decision = self.selected_decision();
                self.respond(decision);
            }
            KeyCode::Esc => self.cancel_turn(),
            _ => {}
        }
    }

    /// Commands can be typed while an approval waits. Returns whether the key went to the command.
    fn key_in_approval_command(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let typing_command = self.approval_command_input && self.editor.text().starts_with('/');
        match key.code {
            KeyCode::Char('/') if !control && self.editor.is_empty() => {
                self.editor.insert("/");
                self.approval_command_input = true;
            }
            _ if !typing_command => return false,
            KeyCode::Char(c) if !control => self.editor.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Enter if key.modifiers.is_empty() => self.submit(),
            KeyCode::Esc => {
                self.editor.clear();
                self.approval_command_input = false;
            }
            _ => return false,
        }
        true
    }

    fn key_in_composer(&mut self, key: KeyEvent) {
        if self.common_key(key) || self.composer_shortcut(key) || self.key_in_suggestions(key) {
            return;
        }
        match key.code {
            KeyCode::Char('r') if matches!(self.link, Link::Stopped) && self.editor.is_empty() => {
                self.switch(self.connection.session.clone());
            }
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                self.editor.insert("\n");
            }
            KeyCode::Enter => {
                self.complete();
                self.submit();
            }
            KeyCode::BackTab => self.cycle_effort(),
            KeyCode::Esc => self.cancel_turn(),
            _ => {
                self.editor.key(key);
            }
        }
    }

    fn composer_shortcut(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Char('c') => self.editor.clear(),
            KeyCode::Char('j') => self.editor.insert("\n"),
            KeyCode::Char('s') => self.connection.list_sessions(),
            _ => return false,
        }
        true
    }

    fn key_in_suggestions(&mut self, key: KeyEvent) -> bool {
        if self.suggestions().is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Tab => self.complete(),
            KeyCode::Up => self.move_suggestion(-1),
            KeyCode::Down => self.move_suggestion(1),
            _ => return false,
        }
        true
    }

    fn typed_command(&self) -> Option<&str> {
        self.editor
            .text()
            .strip_prefix('/')
            .filter(|t| !t.contains(char::is_whitespace))
    }

    pub fn sync_suggestion_selection(&mut self) {
        let typed = self.typed_command().map(str::to_owned);
        if typed != self.suggestion_filter {
            self.suggestion_filter = typed;
            self.selected_suggestion = 0;
        }
    }

    pub fn selected_suggestion(&self) -> usize {
        self.selected_suggestion
            .min(self.suggestions().len().saturating_sub(1))
    }

    fn move_suggestion(&mut self, direction: isize) {
        let len = self.suggestions().len() as isize;
        let current = self.selected_suggestion() as isize;
        self.selected_suggestion = (current + direction).rem_euclid(len) as usize;
    }

    pub fn suggestions(&self) -> Vec<CommandInfo> {
        let Some(typed) = self.typed_command() else {
            return Vec::new();
        };
        let own = [
            ("keys", "Show the keyboard shortcuts"),
            ("new", "Start another session here"),
            ("quit", "Stop the session and leave"),
            ("reload", "Reload the configuration"),
            ("sessions", "Open another session"),
            ("suspend", "Leave; the session goes on"),
        ];
        let own = own.map(|(name, description)| CommandInfo {
            name: name.into(),
            description: description.into(),
            plugin: "rh".into(),
        });
        let mut all: Vec<_> = self.commands.iter().cloned().chain(own).collect();
        all.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| (a.plugin != "rh").cmp(&(b.plugin != "rh")))
        });
        all.retain(|c| c.name.starts_with(typed));
        all
    }

    fn complete(&mut self) {
        let selected = self.selected_suggestion();
        if let Some(command) = self.suggestions().get(selected) {
            let text = format!("/{} ", command.name);
            self.editor.set(text.clone());
            self.command_completion = (command.plugin != "rh").then_some(text);
        }
    }

    fn cycle_effort(&mut self) {
        let (model, current) = self
            .live
            .as_ref()
            .map(|live| {
                (
                    live.0.state.meta.model.as_deref(),
                    live.0.state.meta.effort.as_deref(),
                )
            })
            .unwrap_or((None, None));
        self.call(methods::UPDATE, json!({"effort": next_effort(model, current)}));
    }
}

#[cfg(test)]
mod tests {
    use super::{App, CopyOutcome, Link, Selection, copy_command, next_effort, send_to_terminal_clipboard};
    use crate::connection;
    use crate::text;
    use crate::view;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use rholet_client::{RpcClient, Wire};
    use rholet_protocol::{Snapshot, now_ms};
    use serde_json::{Value, json};
    use std::{
        env, fs,
        io::{self, ErrorKind, Write},
        process,
        sync::Mutex,
    };

    #[tokio::test]
    async fn a_slow_command_list_of_the_previous_session_does_not_replace_the_current_one() {
        let (connection, mut inbox) = connection::tests::detached();
        let mut app = App::new(connection);
        let state = view::tests::Fixture::new(40, 12).await.app.live.unwrap().0;
        let (near, mut previous) = Wire::pair();
        app.on_message(connection::Message::Snapshot(
            Box::new(state.clone()),
            RpcClient::new(near).0,
        ));
        let asked: Value = serde_json::from_str(&previous.rx.recv().await.unwrap()).unwrap();
        let (near, mut current) = Wire::pair();
        app.on_message(connection::Message::Snapshot(
            Box::new(state),
            RpcClient::new(near).0,
        ));
        let reply = |id: &Value, name: &str| {
            json!({"jsonrpc": "2.0", "id": id,
                "result": [{"name": name, "description": "", "plugin": "p"}]})
            .to_string()
        };
        let asked_now: Value = serde_json::from_str(&current.rx.recv().await.unwrap()).unwrap();
        current.tx.send(reply(&asked_now["id"], "current")).await.unwrap();
        app.on_message(inbox.recv().await.unwrap());
        let _ = previous.tx.send(reply(&asked["id"], "previous")).await;
        while previous.rx.recv().await.is_some() {}
        while let Ok(message) = inbox.try_recv() {
            app.on_message(message);
        }
        let names: Vec<_> = app.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["current"]);
    }

    fn approval_event(id: &str) -> Value {
        json!({"type": "approval.requested", "approval": {
            "id": id, "title": "write x", "detail": "+new", "created_at": 1}})
    }

    #[tokio::test]
    async fn a_command_left_over_from_an_earlier_approval_does_not_capture_the_next_one() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        f.event(approval_event("a1"));
        f.screen();
        f.type_text("/sus");
        f.event(json!({"type": "approval.resolved", "approval_id": "a1", "decision": "allow"}));
        f.event(approval_event("a2"));
        f.screen();
        f.type_text("n");
        assert_eq!(f.app.editor.text(), "/sus");
        assert!(f.screen().contains("❯ 3. Deny"), "{}", f.screen());
    }

    #[tokio::test]
    async fn control_c_and_d_edit_a_form_answer_before_they_leave() {
        let mut f = view::tests::Fixture::new(60, 18).await;
        f.event(view::tests::required_text_event());
        f.screen();
        f.type_text("xyz");
        f.key(KeyCode::Home, KeyModifiers::NONE);
        f.key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(!f.app.quit);
        let form = f.app.elicitation_form.as_mut().unwrap();
        assert_eq!(form.focused_text().unwrap().text(), "yz");
        f.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!f.app.quit);
        f.type_text("z");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(f.request().await["params"]["content"], json!({"api_key": "z"}));
    }

    #[tokio::test]
    async fn older_history_can_be_requested_again_after_it_failed() {
        let mut f = view::tests::Fixture::new(40, 12).await;
        f.event(view::tests::message(
            "2",
            "user",
            json!([{"type": "text", "text": "hello"}]),
        ));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        let request = f.request().await;
        assert_eq!(request["method"], "session.history");
        let error = json!({"jsonrpc": "2.0", "id": request["id"],
            "error": {"code": -32603, "message": "cannot read the journal"}});
        f.server.tx.send(error.to_string()).await.unwrap();
        let failed = f._inbox.recv().await.unwrap();
        f.app.on_message(failed);
        assert!(f.screen().contains("cannot read the journal"), "{}", f.screen());
        nothing_was_requested(&mut f).await;

        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        f.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(f.request().await["method"], "session.history");
    }

    #[tokio::test]
    async fn a_form_keeps_its_answers_when_the_connection_comes_back() {
        let mut f = view::tests::Fixture::new(60, 18).await;
        f.event(view::tests::required_text_event());
        f.screen();
        f.type_text("half an answer");
        let snapshot = snapshot_of(&f, "s");
        f.app.on_message(connection::Message::Disconnected("gone".into()));
        assert!(!f.screen().contains("half an answer"));
        let (near, _server) = Wire::pair();
        f.app
            .on_message(connection::Message::Snapshot(snapshot, RpcClient::new(near).0));
        assert!(f.screen().contains("half an answer"), "{}", f.screen());
    }

    fn snapshot_of(f: &view::tests::Fixture, session: &str) -> Box<Snapshot> {
        let mut snapshot = f.app.live.as_ref().unwrap().0.clone();
        snapshot.state.meta.id = session.into();
        Box::new(snapshot)
    }

    #[tokio::test]
    async fn a_late_snapshot_of_the_previous_session_does_not_come_back_after_switching() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.event(view::tests::message(
            "1",
            "user",
            json!([{"type": "text", "text": "old question"}]),
        ));
        let late = snapshot_of(&f, "s");
        let Link::Up(rpc) = &f.app.link else {
            panic!("connected")
        };
        let rpc = rpc.clone();
        f.app.switch("other".into());
        f.app.on_message(connection::Message::Snapshot(late, rpc));
        assert!(!f.screen().contains("old question"), "{}", f.screen());
        f.type_text("for the other session");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(f.app.editor.text(), "for the other session");
    }

    #[test]
    fn effort_rotation_covers_every_level_and_restarts_after_max_or_default() {
        assert_eq!(next_effort(None, None), "none");
        assert_eq!(next_effort(None, Some("none")), "minimal");
        assert_eq!(next_effort(None, Some("minimal")), "low");
        assert_eq!(next_effort(None, Some("low")), "medium");
        assert_eq!(next_effort(None, Some("medium")), "high");
        assert_eq!(next_effort(None, Some("high")), "xhigh");
        assert_eq!(next_effort(None, Some("xhigh")), "max");
        assert_eq!(next_effort(None, Some("max")), "none");
        assert_eq!(next_effort(None, Some("default")), "none");
    }

    #[test]
    fn anthropic_effort_rotation_excludes_values_the_api_rejects() {
        assert_eq!(next_effort(Some("anthropic/claude"), None), "low");
        assert_eq!(next_effort(Some("anthropic/claude"), Some("low")), "medium");
        assert_eq!(next_effort(Some("anthropic/claude"), Some("max")), "low");
        assert_eq!(next_effort(Some("anthropic/claude"), Some("none")), "low");
    }

    #[tokio::test]
    async fn a_prompt_waits_while_a_new_session_is_created() {
        let (connection, _inbox) = connection::tests::detached();
        let mut app = App::new(connection);
        app.editor.set("send after switching");
        app.creating_session = true;
        app.submit();
        assert_eq!(app.editor.text(), "send after switching");
        assert_eq!(
            app.local.last().map(|notice| notice.text.as_str()),
            Some("creating a new session; wait before sending")
        );
    }

    #[tokio::test]
    async fn a_failed_new_session_releases_waiting_input() {
        let (connection, _inbox) = connection::tests::detached();
        let mut app = App::new(connection);
        app.creating_session = true;
        app.on_message(connection::Message::CreateFailed("cannot create".into()));
        assert!(!app.creating_session);
        assert_eq!(
            app.local.last().map(|notice| notice.text.as_str()),
            Some("cannot create")
        );
    }

    #[tokio::test]
    async fn copying_clears_the_selection() {
        let (connection, _inbox) = connection::tests::detached();
        let mut app = App::new(connection);
        app.copy_rows = vec![Some(text::CopyText {
            prefix_width: 0,
            copied_prefix_width: 0,
            continuation: false,
            leading: String::new(),
            text: "copy me".into(),
            links: Vec::new(),
        })];
        app.selection = Some(Selection {
            anchor: (0, 0),
            head: (0, 6),
        });
        app.copy = |text| {
            assert_eq!(text, "copy me");
            CopyOutcome::Clipboard
        };
        app.finish_selection();
        assert_eq!(app.selection, None);
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CONTROL: KeyModifiers = KeyModifiers::CONTROL;

    async fn nothing_was_requested(f: &mut view::tests::Fixture) {
        f.app.call("marker", json!({}));
        assert_eq!(f.request().await["method"], "marker");
    }

    async fn reply(f: &mut view::tests::Fixture, request: &Value, result: Value) {
        let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
        f.server.tx.send(reply.to_string()).await.unwrap();
        let message = f._inbox.recv().await.unwrap();
        f.app.on_message(message);
    }

    #[tokio::test]
    async fn the_next_history_page_starts_where_the_loaded_one_ended() {
        let mut f = view::tests::Fixture::new(40, 12).await;
        f.event(text_message("3", "newest"));
        f.app.has_history = true;
        f.app.history_before = Some("3".into());
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        let request = f.request().await;
        assert_eq!(request["params"]["before"], "3");
        let older = text_message("2", "older")["message"].clone();
        let page = json!({"messages": [older], "tools": [], "has_more": true, "next_before": "2"});
        reply(&mut f, &request, page).await;
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        assert_eq!(f.request().await["params"]["before"], "2");
    }

    fn text_message(id: &str, text: &str) -> Value {
        view::tests::message(id, "assistant", json!([{"type": "text", "text": text}]))
    }

    fn long_output(f: &mut view::tests::Fixture) {
        let call = json!([{"type": "tool_call", "id": "c", "name": "ls", "input": {}}]);
        f.event(view::tests::message("m", "assistant", call));
        let run = json!({"call_id": "c", "name": "ls", "input": {}, "title": "ls", "status": "running"});
        f.event(json!({"type": "tool.started", "run": run}));
        let content = json!([{"type": "text", "text": "1\n2\n3\n4\n5\n6\n7\n8\n9"}]);
        f.event(json!({"type": "tool.finished", "call_id": "c", "status": "completed", "content": content}));
    }

    #[tokio::test]
    async fn control_keys_edit_the_input() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.type_text("one two");
        let steps: [(&str, &str, &str); 11] = [
            ("a", "x", "xone two"),
            ("e", "y", "xone twoy"),
            ("bd", "", "xone two"),
            ("h", "", "xone tw"),
            ("bbf", "-", "xone t-w"),
            ("k", "", "xone t-"),
            ("w", "", "xone "),
            ("j", "z", "xone \nz"),
            ("u", "", "xone \n"),
            ("o", "", "xone \n"),
            ("c", "", ""),
        ];
        for (keys, typed, expected) in steps {
            keys.chars().for_each(|c| f.key(KeyCode::Char(c), CONTROL));
            f.type_text(typed);
            assert_eq!(f.app.editor.text(), expected, "after Ctrl+{keys}");
            assert!(!f.app.quit);
        }
        f.key(KeyCode::Char('c'), CONTROL);
        assert!(f.app.quit);
    }

    #[tokio::test]
    async fn plain_letters_are_typed_and_control_d_leaves_an_empty_input() {
        for word in ["c", "doc", "rust"] {
            let mut f = view::tests::Fixture::new(60, 14).await;
            f.type_text(word);
            assert_eq!(f.app.editor.text(), word);
            assert!(!f.app.quit);
        }
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.key(KeyCode::Char('d'), CONTROL);
        assert!(f.app.quit);
    }

    #[tokio::test]
    async fn navigation_keys_move_through_the_input() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.type_text("ab");
        f.key(KeyCode::Enter, KeyModifiers::SHIFT);
        f.type_text("cd");
        let steps: [(&[KeyCode], &str, &str); 6] = [
            (&[KeyCode::Home], "1", "ab\n1cd"),
            (&[KeyCode::End], "2", "ab\n1cd2"),
            (&[KeyCode::Left, KeyCode::Delete], "", "ab\n1cd"),
            (&[KeyCode::Up], "3", "ab3\n1cd"),
            (&[KeyCode::Down], "4", "ab3\n1cd4"),
            (
                &[KeyCode::Backspace, KeyCode::Left, KeyCode::Right],
                "5",
                "ab3\n1cd5",
            ),
        ];
        for (keys, typed, expected) in steps {
            keys.iter().for_each(|key| f.key(*key, NONE));
            f.type_text(typed);
            assert_eq!(f.app.editor.text(), expected, "after {keys:?}");
        }
    }

    #[tokio::test]
    async fn a_released_key_is_not_typed_again() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.type_text("a");
        f.app.on_terminal(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            NONE,
            KeyEventKind::Release,
        )));
        assert_eq!(f.app.editor.text(), "a");
    }

    #[tokio::test]
    async fn control_o_shows_and_hides_the_full_tool_output() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        long_output(&mut f);
        assert!(f.screen().contains("3 more lines (Ctrl+O)"));
        f.key(KeyCode::Char('o'), CONTROL);
        assert!(!f.screen().contains("more lines"));
        f.key(KeyCode::Char('o'), CONTROL);
        assert!(f.screen().contains("3 more lines (Ctrl+O)"));
    }

    #[tokio::test]
    async fn escape_cancels_only_a_running_turn() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.key(KeyCode::Esc, NONE);
        nothing_was_requested(&mut f).await;
        f.event(json!({"type": "turn.started", "turn_id": "t"}));
        f.key(KeyCode::Esc, NONE);
        assert_eq!(f.request().await["method"], "session.cancel");
    }

    #[tokio::test]
    async fn the_spinner_turns_only_while_a_turn_runs() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        assert!(!f.app.is_busy());
        f.event(json!({"type": "turn.started", "turn_id": "t"}));
        assert!(f.app.is_busy());
        let mut frames = Vec::new();
        for _ in 0..3 {
            let screen = f.screen();
            let status = screen.lines().last().unwrap();
            frames.push(status.split(" working").next().unwrap().to_owned());
            f.app.tick();
        }
        assert!(frames[0] != frames[1] && frames[1] != frames[2] && frames[0] != frames[2]);
        f.event(json!({"type": "turn.finished", "turn_id": "t", "outcome": {"type": "completed"}}));
        assert!(!f.app.is_busy());
    }

    #[tokio::test]
    async fn r_restarts_a_stopped_session_only_when_nothing_is_typed() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.app.on_message(connection::Message::Stopped);
        f.type_text("x");
        f.type_text("r");
        assert_eq!(f.app.editor.text(), "xr");
        assert!(matches!(f.app.link, Link::Stopped));
        f.app.editor.clear();
        f.type_text("r");
        assert_eq!(f.app.editor.text(), "");
        assert!(matches!(f.app.link, Link::Down(_)));
    }

    #[tokio::test]
    async fn own_commands_and_shortcuts_do_not_reach_the_model() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.type_text("/keys");
        f.key(KeyCode::Enter, NONE);
        assert!(f.screen().contains(" Keys "));
        f.key(KeyCode::Esc, NONE);
        f.key(KeyCode::F(1), NONE);
        assert!(f.screen().contains(" Keys "));
        f.key(KeyCode::Esc, NONE);

        f.type_text("/sessions");
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;
        let listed = f._inbox.recv().await.unwrap();
        assert!(matches!(
            listed,
            connection::Message::Sessions(_) | connection::Message::Error(_)
        ));
        f.key(KeyCode::Char('s'), CONTROL);
        nothing_was_requested(&mut f).await;
        let listed = f._inbox.recv().await.unwrap();
        assert!(matches!(
            listed,
            connection::Message::Sessions(_) | connection::Message::Error(_)
        ));

        f.event(json!({"type": "session.updated", "model": "p/m"}));
        f.type_text("/new");
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;
        match f._inbox.recv().await.unwrap() {
            connection::Message::CreateFailed(error) => assert!(error.contains("/work"), "{error}"),
            _ => panic!("the working directory does not exist"),
        }
    }

    #[tokio::test]
    async fn typing_more_of_a_command_selects_its_first_suggestion_again() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.type_text("/");
        f.key(KeyCode::Down, NONE);
        f.key(KeyCode::Down, NONE);
        assert_eq!(f.app.selected_suggestion(), 2);
        f.type_text("s");
        assert!(f.screen().contains("→ /sessions"), "{}", f.screen());
        f.key(KeyCode::Down, NONE);
        assert!(f.screen().contains("→ /suspend"), "{}", f.screen());
    }

    #[tokio::test]
    async fn pasted_text_goes_where_the_user_is_typing() {
        let mut f = view::tests::Fixture::new(60, 18).await;
        f.app.on_terminal(Event::Paste("/s".into()));
        assert_eq!(f.app.editor.text(), "/s");
        assert!(f.screen().contains("→ /sessions"));
        f.app.editor.clear();

        f.app.open_models();
        f.app.on_terminal(Event::Paste("gpt\r\n".into()));
        assert!(f.screen().contains("filter: gpt "), "{}", f.screen());
        f.key(KeyCode::Esc, NONE);

        f.event(approval_event("a1"));
        f.app.on_terminal(Event::Paste("y".into()));
        assert_eq!(f.app.editor.text(), "");
        f.event(json!({"type": "approval.resolved", "approval_id": "a1", "decision": "allow"}));

        f.event(view::tests::required_text_event());
        f.screen();
        f.app.on_terminal(Event::Paste("pasted key".into()));
        assert_eq!(f.app.editor.text(), "");
        assert!(f.screen().contains("pasted key"), "{}", f.screen());
    }

    #[tokio::test]
    async fn each_approval_key_selects_its_own_choice() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        f.event(approval_event("a1"));
        let steps = [
            (KeyCode::Char('n'), "❯ 3. Deny"),
            (KeyCode::Char('y'), "❯ 1. Allow once"),
            (KeyCode::Char('a'), "❯ 2. Always allow"),
            (KeyCode::Char('3'), "❯ 3. Deny"),
            (KeyCode::Char('1'), "❯ 1. Allow once"),
            (KeyCode::Char('N'), "❯ 3. Deny"),
            (KeyCode::Char('4'), "❯ 3. Deny"),
            (KeyCode::Char('0'), "❯ 3. Deny"),
            (KeyCode::Char('x'), "❯ 3. Deny"),
            (KeyCode::Up, "❯ 2. Always allow"),
            (KeyCode::Left, "❯ 1. Allow once"),
            (KeyCode::Up, "❯ 3. Deny"),
            (KeyCode::Right, "❯ 1. Allow once"),
        ];
        for (key, selected) in steps {
            f.key(key, NONE);
            assert!(f.screen().contains(selected), "after {key:?}\n{}", f.screen());
        }
        nothing_was_requested(&mut f).await;
    }

    #[tokio::test]
    async fn only_a_plain_enter_on_a_visible_and_seen_approval_answers_it() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        f.event(approval_event("a1"));
        f.screen();
        f.app.approval_seen.as_mut().unwrap().1 = now_ms() + 60_000;
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;

        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::ALT);
        nothing_was_requested(&mut f).await;
        f.key(KeyCode::Enter, NONE);
        assert_eq!(f.request().await["method"], "approval.respond");

        let mut f = view::tests::Fixture::new(40, 3).await;
        f.event(approval_event("a1"));
        f.screen();
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;
    }

    #[tokio::test]
    async fn a_command_can_be_corrected_and_dropped_during_an_approval() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        f.event(json!({"type": "turn.started", "turn_id": "t"}));
        f.event(approval_event("a1"));
        f.screen();
        f.type_text("/sy");
        f.key(KeyCode::Backspace, NONE);
        assert_eq!(f.app.editor.text(), "/s");
        f.key(KeyCode::Esc, NONE);
        assert_eq!(f.app.editor.text(), "");
        nothing_was_requested(&mut f).await;
        f.key(KeyCode::Esc, NONE);
        assert_eq!(f.request().await["method"], "session.cancel");
    }

    #[tokio::test]
    async fn an_approval_leaves_an_earlier_draft_alone() {
        let mut f = view::tests::Fixture::new(60, 20).await;
        f.type_text("draft");
        f.event(approval_event("a1"));
        f.screen();
        f.type_text("/x");
        f.key(KeyCode::Backspace, NONE);
        f.key(KeyCode::Char('c'), CONTROL);
        f.key(KeyCode::Char('d'), CONTROL);
        f.key(KeyCode::Esc, NONE);
        assert_eq!(f.app.editor.text(), "draft");
        assert!(!f.app.quit);
        nothing_was_requested(&mut f).await;
    }

    #[tokio::test]
    async fn an_approval_can_be_read_and_left_with_the_usual_keys() {
        for key in ['c', 'd'] {
            let mut f = view::tests::Fixture::new(60, 20).await;
            f.event(approval_event("a1"));
            f.type_text(&key.to_string());
            assert!(!f.app.quit);
            f.key(KeyCode::Char(key), CONTROL);
            assert!(f.app.quit);
        }
        let mut f = view::tests::Fixture::new(60, 24).await;
        long_output(&mut f);
        f.event(approval_event("a1"));
        f.type_text("o");
        assert!(f.screen().contains("3 more lines (Ctrl+O)"), "{}", f.screen());
        f.key(KeyCode::Char('o'), CONTROL);
        assert!(!f.screen().contains("more lines"));
        f.key(KeyCode::F(1), NONE);
        assert!(f.screen().contains(" Keys "));
        f.key(KeyCode::Esc, NONE);
        f.event(text_message("2", &["line"; 60].join("\n\n")));
        let bottom = f.screen();
        f.key(KeyCode::PageUp, NONE);
        assert!(f.screen() != bottom);
        f.key(KeyCode::PageDown, NONE);
        assert_eq!(f.screen(), bottom);
    }

    #[tokio::test]
    async fn a_form_can_be_read_with_the_usual_keys() {
        let mut f = view::tests::Fixture::new(60, 24).await;
        long_output(&mut f);
        f.event(view::tests::required_text_event());
        assert!(f.screen().contains("3 more lines (Ctrl+O)"), "{}", f.screen());
        f.key(KeyCode::Char('o'), CONTROL);
        assert!(!f.screen().contains("more lines"));
        f.key(KeyCode::F(1), NONE);
        assert!(f.screen().contains(" Keys "));
        f.key(KeyCode::Esc, NONE);
        f.event(text_message("2", &["line"; 60].join("\n\n")));
        let bottom = f.screen();
        f.key(KeyCode::PageUp, NONE);
        assert!(f.screen() != bottom);
        f.key(KeyCode::PageDown, NONE);
        assert_eq!(f.screen(), bottom);
        nothing_was_requested(&mut f).await;
    }

    #[tokio::test]
    async fn a_form_without_room_only_lets_the_turn_be_cancelled() {
        let mut f = view::tests::Fixture::new(40, 3).await;
        f.event(view::tests::required_text_event());
        f.screen();
        assert!(!f.app.form_interactive);
        f.key(KeyCode::Esc, NONE);
        nothing_was_requested(&mut f).await;
        f.event(json!({"type": "turn.started", "turn_id": "t"}));
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;
        f.key(KeyCode::Esc, NONE);
        assert_eq!(f.request().await["method"], "session.cancel");
    }

    #[tokio::test]
    async fn an_address_that_is_cut_off_cannot_be_confirmed_as_opened_by_hand() {
        let mut f = view::tests::Fixture::new(30, 10).await;
        let url = format!("https://mcp.example.com/{}", "a".repeat(900));
        f.event(json!({"type": "elicitation.requested", "elicitation": {
            "id": "e", "message": "Enter your key", "url": url, "created_at": 1}}));
        f.screen();
        f.key(KeyCode::Right, NONE);
        f.key(KeyCode::Enter, NONE);
        nothing_was_requested(&mut f).await;
        assert!(f.screen().contains("Address hidden"), "{}", f.screen());
    }

    #[tokio::test]
    async fn help_stays_open_while_it_is_scrolled() {
        let mut f = view::tests::Fixture::new(60, 10).await;
        f.key(KeyCode::F(1), NONE);
        let top = f.screen();
        assert!(top.contains("new line"), "{top}");
        f.key(KeyCode::Down, NONE);
        f.key(KeyCode::Down, NONE);
        assert!(!f.screen().contains("new line"));
        f.key(KeyCode::Up, NONE);
        f.key(KeyCode::Up, NONE);
        assert_eq!(f.screen(), top);
        f.type_text("q");
        assert!(!f.screen().contains(" Keys "));
        assert_eq!(f.app.editor.text(), "");
    }

    async fn model_picker() -> view::tests::Fixture {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.app.open_models();
        let request = f.request().await;
        reply(&mut f, &request, json!(["a/one", "p/m", "z/two"])).await;
        f
    }

    #[tokio::test]
    async fn the_model_picker_starts_at_the_current_model_and_stays_in_the_list() {
        let (up, down) = (KeyCode::Up, KeyCode::Down);
        let steps: [(&[KeyCode], &str); 4] = [
            (&[], "p/m"),
            (&[down, down, down], "z/two"),
            (&[up, up, up], "a/one"),
            (&[down, down, up], "p/m"),
        ];
        for (keys, chosen) in steps {
            let mut f = model_picker().await;
            keys.iter().for_each(|key| f.key(*key, NONE));
            f.key(KeyCode::Enter, NONE);
            assert_eq!(f.request().await["params"], json!({"model": chosen}), "{keys:?}");
        }
    }

    #[tokio::test]
    async fn the_model_filter_is_edited_and_closed_like_an_input() {
        let mut f = model_picker().await;
        f.type_text("cu");
        f.key(KeyCode::Char('x'), CONTROL);
        assert!(f.screen().contains("filter: cu "), "{}", f.screen());
        f.key(KeyCode::Backspace, NONE);
        assert!(f.screen().contains("filter: c "), "{}", f.screen());
        f.key(KeyCode::Char('u'), CONTROL);
        assert!(f.screen().contains("filter: type to filter"), "{}", f.screen());
        f.key(KeyCode::Char('c'), CONTROL);
        assert!(!f.screen().contains(" Models ") && !f.app.quit);

        let mut f = model_picker().await;
        f.key(KeyCode::Esc, NONE);
        assert!(!f.screen().contains(" Models "));
        nothing_was_requested(&mut f).await;
    }

    #[tokio::test]
    async fn the_session_list_opens_the_selected_session() {
        let list = || connection::Message::Sessions(view::tests::session_list(&["idle", "idle", "idle"]));
        let (up, down) = (KeyCode::Up, KeyCode::Down);
        let steps: [(&[KeyCode], &str); 4] = [
            (&[up], "s0"),
            (&[down], "s1"),
            (&[down, down, down], "s2"),
            (&[down, down, up], "s1"),
        ];
        for (keys, chosen) in steps {
            let mut f = view::tests::Fixture::new(60, 14).await;
            f.app.on_message(list());
            keys.iter().for_each(|key| f.key(*key, NONE));
            f.type_text("c");
            assert!(f.screen().contains(" Sessions "));
            f.key(KeyCode::Enter, NONE);
            assert!(!f.screen().contains(" Sessions "));
            assert_eq!(f.app.connection.session.as_str(), chosen, "{keys:?}");
        }
        for (key, modifiers) in [(KeyCode::Esc, NONE), (KeyCode::Char('c'), CONTROL)] {
            let mut f = view::tests::Fixture::new(60, 14).await;
            f.app.on_message(list());
            f.key(key, modifiers);
            assert!(!f.screen().contains(" Sessions ") && !f.app.quit);
            assert_eq!(f.app.connection.session.as_str(), "s");
        }
    }

    #[tokio::test]
    async fn a_page_of_history_brings_its_tool_output() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.event(text_message("2", "newer"));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.key(KeyCode::PageUp, NONE);
        f.screen();
        f.screen();
        let request = f.request().await;
        assert_eq!(request["method"], "session.history");
        nothing_was_requested(&mut f).await;
        let page = json!({
            "messages": [{"id": "1", "role": "assistant", "created_at": 0,
                "blocks": [{"type": "tool_call", "id": "old", "name": "ls", "input": {}}]}],
            "tools": [{"call_id": "old", "name": "ls", "input": {}, "title": "ls old", "status": "completed",
                "content": [{"type": "text", "text": "old output"}]}],
            "has_more": false
        });
        reply(&mut f, &request, page).await;
        let screen = f.screen();
        assert!(
            screen.contains("ls old") && screen.contains("old output"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn a_page_of_history_from_before_a_reconnect_is_ignored() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.event(text_message("2", "newer"));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.key(KeyCode::PageUp, NONE);
        f.screen();
        let request = f.request().await;
        let snapshot = snapshot_of(&f, "s");
        let (near, _server) = Wire::pair();
        f.app
            .on_message(connection::Message::Snapshot(snapshot, RpcClient::new(near).0));
        let page = json!({"tools": [], "has_more": false, "messages": [{"id": "1", "role": "user",
            "created_at": 0, "blocks": [{"type": "text", "text": "stale page"}]}]});
        reply(&mut f, &request, page).await;
        assert!(!f.screen().contains("stale page"), "{}", f.screen());
    }

    #[tokio::test]
    async fn history_is_not_loaded_after_scrolling_back_to_the_end() {
        let mut f = view::tests::Fixture::new(60, 14).await;
        f.event(text_message("2", "short"));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.key(KeyCode::PageUp, NONE);
        f.key(KeyCode::PageDown, NONE);
        f.screen();
        nothing_was_requested(&mut f).await;
    }

    fn mouse(f: &mut view::tests::Fixture, kind: MouseEventKind, row: u16, column: u16) {
        f.app.on_terminal(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: NONE,
        }));
    }

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[tokio::test]
    async fn dragging_copies_from_the_first_to_the_last_cell() {
        static COPIED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut f = view::tests::Fixture::new(60, 10).await;
        f.app.copy = |text| {
            COPIED.lock().unwrap().push(text.to_owned());
            CopyOutcome::Clipboard
        };
        f.event(text_message("1", "first\nsecond"));
        f.screen();

        mouse(&mut f, DOWN, 0, 2);
        mouse(&mut f, DRAG, 1, 1);
        assert_eq!(f.app.selected_text(), "rst\nse");
        mouse(&mut f, UP, 1, 2);
        assert_eq!(COPIED.lock().unwrap().split_off(0), ["rst\nsec"]);
        assert!(f.screen().contains("copied 7 characters"));

        mouse(&mut f, DOWN, 0, 0);
        assert!(!f.screen().contains("copied"));
        mouse(&mut f, UP, 500, 500);
        assert_eq!(COPIED.lock().unwrap().split_off(0), ["first\nsecond"]);

        mouse(&mut f, DOWN, 1, 3);
        mouse(&mut f, UP, 1, 3);
        let below = f.app.height as u16;
        mouse(&mut f, DOWN, below, 0);
        mouse(&mut f, UP, 0, 4);
        mouse(&mut f, DOWN, below + 1, 0);
        mouse(&mut f, UP, 0, 4);
        f.key(KeyCode::F(1), NONE);
        mouse(&mut f, DOWN, 0, 0);
        mouse(&mut f, UP, 0, 4);
        assert_eq!(COPIED.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_copy_that_may_have_failed_is_not_reported_as_done() {
        type Copier = fn(&str) -> CopyOutcome;
        let outcomes: [(Copier, &str); 2] = [
            (
                |_| CopyOutcome::TerminalUnconfirmed,
                "sent 5 characters; terminal clipboard support is unknown",
            ),
            (|_| CopyOutcome::Unavailable, "clipboard is unavailable"),
        ];
        for (copy, status) in outcomes {
            let mut f = view::tests::Fixture::new(100, 10).await;
            f.app.copy = copy;
            f.event(text_message("1", "hello"));
            f.screen();
            mouse(&mut f, DOWN, 0, 0);
            mouse(&mut f, UP, 0, 4);
            assert!(f.screen().contains(status), "{}", f.screen());
        }
    }

    #[tokio::test]
    async fn the_wheel_scrolls_the_conversation() {
        let mut f = view::tests::Fixture::new(20, 8).await;
        let text = (0..20).map(|i| format!("- n{i}")).collect::<Vec<_>>().join("\n");
        f.event(text_message("1", &text));
        assert!(f.screen().starts_with("• n16\n"));
        mouse(&mut f, MouseEventKind::ScrollUp, 0, 0);
        assert!(f.screen().starts_with("• n13\n"), "{}", f.screen());
        mouse(&mut f, MouseEventKind::ScrollDown, 0, 0);
        assert!(f.screen().starts_with("• n16\n"), "{}", f.screen());
    }

    #[tokio::test]
    async fn a_drag_over_a_generated_prefix_copies_only_the_text_beside_it() {
        let (connection, _inbox) = connection::tests::detached();
        let mut app = App::new(connection);
        app.copy_rows = vec![Some(text::CopyText {
            prefix_width: 4,
            copied_prefix_width: 2,
            continuation: false,
            leading: String::new(),
            text: "  code".into(),
            links: Vec::new(),
        })];
        let mut copied = |from: usize, to: usize| {
            app.selection = Some(Selection {
                anchor: (0, from),
                head: (0, to),
            });
            app.selected_text()
        };
        assert_eq!(copied(0, 7), "  code");
        assert_eq!(copied(1, 4), " c");
        assert_eq!(copied(2, 5), "co");
        assert_eq!(copied(3, 5), "co");
        assert_eq!(copied(5, 7), "ode");
        assert_eq!(copied(2, 3), "");
    }

    #[test]
    fn a_clipboard_command_counts_only_when_it_took_the_text() {
        let file = env::temp_dir().join(format!("rholet-copy-{}", process::id()));
        let path = file.to_str().unwrap();
        assert!(copy_command("sh", &["-c", "cat > \"$0\"", path], "日本 text"));
        let copied = fs::read_to_string(&file).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(copied, "日本 text");
        assert!(!copy_command("sh", &["-c", "cat > /dev/null; exit 1"], "text"));
        assert!(!copy_command("/missing/rholet-copy-test", &[], "text"));
    }

    #[test]
    fn the_terminal_clipboard_sequence_must_be_written_out() {
        struct Terminal {
            written: Vec<u8>,
            flushes: bool,
        }
        impl Write for &mut Terminal {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.written.extend(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.flushes {
                    Ok(())
                } else {
                    Err(ErrorKind::BrokenPipe.into())
                }
            }
        }
        for flushes in [true, false] {
            let mut terminal = Terminal {
                written: Vec::new(),
                flushes,
            };
            assert_eq!(send_to_terminal_clipboard(&mut terminal, "copy me"), flushes);
            assert_eq!(terminal.written, b"\x1b]52;c;Y29weSBtZQ==\x07");
        }
    }
}
