use crate::app;
use crate::editor;
use crate::form;
use crate::hyperlink;
use crate::markdown;
use crate::row;
use crate::text;
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block as Border, Borders, Clear, Paragraph},
};
use rholet_protocol::{
    Approval, Block, CallId, ChatMessage, Elicitation, ElicitationMode, Notice, NoticeLevel, Role,
    SessionState, SessionStatus, ToolRun, ToolStatus, TurnOutcome,
};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    mem,
    sync::Arc,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use url::{Host, Url};

const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
const MAX_INPUT_ROWS: usize = 10;
const MAX_DETAIL_ROWS: usize = 16;
const PREVIEW_ROWS: usize = 6;
const DIM: Style = Style::new().fg(Color::DarkGray);

const KEYS: [(&str, &str); 17] = [
    ("Enter", "send"),
    ("Alt+Enter, Ctrl+J", "new line"),
    ("Esc", "cancel the turn"),
    ("↑/↓ + Enter", "choose an approval"),
    ("Up / Down", "history or command selection"),
    ("PageUp / PageDown", "scroll"),
    ("Drag", "copy transcript text"),
    ("Ctrl+O", "show or hide full tool output"),
    ("Ctrl+S, /sessions", "open another session"),
    ("/model", "choose or set the model"),
    ("/reload", "reload the configuration"),
    ("/new", "start another session here"),
    ("Tab", "complete a command"),
    ("Shift+Tab", "cycle effort"),
    ("Ctrl+C", "clear the input, or leave when it is empty"),
    ("Ctrl+D, /suspend", "leave; the session goes on"),
    ("/quit", "stop the session and leave"),
];

type ToolIndex<'a> = HashMap<&'a str, &'a ToolRun>;

fn tool_index(state: &SessionState) -> ToolIndex<'_> {
    state
        .tools
        .iter()
        .map(|run| (run.call_id.as_str(), run))
        .collect()
}

fn indexed_tool<'a>(tools: &ToolIndex<'a>, id: &CallId) -> Option<&'a ToolRun> {
    tools.get(id.as_str()).copied()
}

fn fingerprint(message: &ChatMessage, tools: &ToolIndex<'_>, width: usize, expanded: bool) -> u64 {
    let mut hasher = DefaultHasher::new();
    (width, expanded, message.blocks.len(), &message.stop_reason).hash(&mut hasher);
    for block in &message.blocks {
        match block {
            Block::Text { text } | Block::Thinking { text, .. } => text.len().hash(&mut hasher),
            Block::ToolCall { id, .. } => {
                if let Some(run) = indexed_tool(tools, id) {
                    (
                        run.status as u8,
                        run.output.len(),
                        &run.output.as_bytes()[run.output.len().saturating_sub(64)..],
                    )
                        .hash(&mut hasher);
                }
            }
            Block::Image { .. } => {}
        }
    }
    hasher.finish()
}

fn styled(text: &str, style: Style, width: usize, first: &str, rest: &str) -> Vec<row::Row> {
    let text = text::plain(text);
    let mut lines = Vec::new();
    for (i, line) in text.lines().enumerate() {
        lines.extend(
            text::wrap_mapped(
                vec![Span::styled(line.to_owned(), style)],
                width,
                if i == 0 { first } else { rest },
                rest,
            )
            .into_iter()
            .map(row::Row::from),
        );
    }
    lines
}

/// Titles and approvals are not terminal output: what `plain` would drop or overwrite may be the
/// part the user has to see.
fn show_controls(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.replace("\r\n", "\n").chars() {
        if c.is_control() && !matches!(c, '\n' | '\t') {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

fn break_truncated_copy(rows: &mut [row::Row]) {
    if let Some(copy) = rows.first_mut().and_then(|row| row.copy.as_mut()) {
        copy.continuation = false;
        copy.leading.clear();
    }
}

fn tool_lines(run: &ToolRun, width: usize, expanded: bool) -> Vec<row::Row> {
    let (mark, color) = match run.status {
        ToolStatus::Pending | ToolStatus::Running => ("●", Color::Yellow),
        ToolStatus::AwaitingApproval => ("?", Color::Magenta),
        ToolStatus::Completed => ("✓", Color::Green),
        ToolStatus::Failed | ToolStatus::Interrupted => ("✗", Color::Red),
        ToolStatus::Denied | ToolStatus::Cancelled => ("−", Color::DarkGray),
    };
    let mut lines: Vec<row::Row> = text::wrap_mapped(
        vec![text::plain(&show_controls(&run.title)).replace('\n', " ").bold()],
        width,
        "  ",
        "    ",
    )
    .into_iter()
    .map(row::Row::from)
    .collect();
    lines[0].line.spans[0] = Span::styled(format!("{mark} "), color);
    let output = if run.status.is_finished() {
        let texts = run.content.iter().map(|block| match block {
            Block::Text { text } => text.as_str(),
            Block::Image { .. } => "[image]",
            _ => "",
        });
        texts.collect::<Vec<_>>().join("\n")
    } else {
        run.output.clone()
    };
    let output = styled(&output, DIM, width, "    ", "    ");
    if expanded || output.len() <= PREVIEW_ROWS {
        lines.extend(output);
    } else if run.status.is_finished() {
        let hidden = output.len() - PREVIEW_ROWS;
        lines.extend(output.into_iter().take(PREVIEW_ROWS));
        lines.push(Line::styled(format!("    … {hidden} more lines (Ctrl+O)"), DIM).into());
    } else {
        let mut output: Vec<_> = output.into_iter().rev().take(PREVIEW_ROWS).rev().collect();
        break_truncated_copy(&mut output);
        lines.extend(output);
    }
    lines
}

fn is_cancelled(message: &ChatMessage) -> bool {
    message.stop_reason.as_deref() == Some("cancelled")
}

fn message_lines(
    message: &ChatMessage,
    tools: &ToolIndex<'_>,
    width: usize,
    expanded: bool,
) -> Vec<row::Row> {
    let mut lines = Vec::new();
    for block in &message.blocks {
        let above = lines.len();
        match (block, message.role) {
            (Block::Text { text }, Role::User) => {
                lines.extend(styled(text, Style::new().bold(), width, "› ", "  "))
            }
            (Block::Text { text }, Role::Assistant) => lines.extend(
                markdown::markdown_mapped(text.trim_end(), width, Style::new())
                    .into_iter()
                    .map(row::Row::from),
            ),
            (Block::Thinking { text, .. }, _) => {
                let shown = markdown::markdown_mapped(text.trim_end(), width, DIM.italic());
                let count = shown.len();
                let mut shown: Vec<_> = shown
                    .into_iter()
                    .map(row::Row::from)
                    .skip(if expanded { 0 } else { count.saturating_sub(3) })
                    .collect();
                if !expanded {
                    break_truncated_copy(&mut shown);
                }
                lines.extend(shown);
            }
            (Block::Image { media_type, .. }, _) => {
                lines.push(Line::styled(format!("  [{media_type}]"), DIM).into())
            }
            (Block::ToolCall { id, name, .. }, _) => match indexed_tool(tools, id) {
                Some(run) => lines.extend(tool_lines(run, width, expanded)),
                None => lines.push(Line::styled(format!("● {name}"), DIM).into()),
            },
        }
        if lines.len() > above {
            lines.push(Line::default().into());
        }
    }
    if is_cancelled(message) {
        lines.push(Line::styled("(cancelled)", DIM).into());
        lines.push(Line::default().into());
    }
    lines
}

fn notice_lines(notice: &Notice, width: usize) -> Vec<row::Row> {
    let color = match notice.level {
        NoticeLevel::Info => Color::Blue,
        NoticeLevel::Warning => Color::Yellow,
        NoticeLevel::Error => Color::Red,
    };
    let mut lines = styled(&notice.text, Style::new().fg(color), width, "│ ", "│ ");
    lines.push(Line::default().into());
    lines
}

fn outcome_lines(state: &SessionState, width: usize) -> Option<Vec<row::Row>> {
    match &state.last_outcome {
        _ if state.turn.is_some() => None,
        Some(TurnOutcome::Failed { error }) => {
            Some(styled(error, Style::new().fg(Color::Red), width, "✗ ", "  "))
        }
        Some(TurnOutcome::Interrupted) => Some(styled(
            "the session process stopped during this turn",
            Style::new().fg(Color::Red),
            width,
            "✗ ",
            "  ",
        )),
        Some(TurnOutcome::Cancelled) if !state.messages.last().is_some_and(is_cancelled) => {
            Some(vec![Line::styled("(cancelled)", DIM).into()])
        }
        _ => None,
    }
}

enum Piece {
    Message(usize),
    Owned(Vec<row::Row>),
}

fn piece_lines<'a>(piece: &'a Piece, cache: &'a row::Cache, state: &'a SessionState) -> &'a [row::Row] {
    match piece {
        Piece::Owned(lines) => lines.as_slice(),
        Piece::Message(index) => cache.messages[&state.messages[*index].id].1.as_slice(),
    }
}

fn transcript_window(app: &mut app::App, width: usize, height: usize) -> Vec<row::Row> {
    let Some(live) = &app.live else { return Vec::new() };
    let state = &live.0.state;
    let tools = tool_index(state);
    let mut notices: Vec<_> = state.notices.iter().chain(&app.local).collect();
    notices.sort_by_key(|n| n.created_at);
    let mut notices = notices.into_iter().peekable();
    let mut pieces = Vec::new();
    for (index, message) in state.messages.iter().enumerate() {
        while let Some(notice) = notices.next_if(|n| n.created_at < message.created_at) {
            pieces.push(Piece::Owned(notice_lines(notice, width)));
        }
        let print = fingerprint(message, &tools, width, app.expanded);
        let cached = app.cache.messages.entry(message.id.clone()).or_default();
        if cached.0 != print {
            *cached = (print, message_lines(message, &tools, width, app.expanded));
        }
        pieces.push(Piece::Message(index));
    }
    for notice in notices {
        pieces.push(Piece::Owned(notice_lines(notice, width)));
    }
    pieces.extend(outcome_lines(state, width).map(Piece::Owned));
    for prompt in &state.queue {
        let text = prompt.blocks.iter().find_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        });
        pieces.push(Piece::Owned(styled(
            text.unwrap_or("[image]"),
            DIM,
            width,
            "› ",
            "  ",
        )));
    }
    if let Some(approval) = state.approvals.first() {
        if app.approval_context_hidden {
            let mut context = approval_title(approval, width);
            context.extend(approval_reason(approval, width));
            pieces.push(Piece::Owned(context));
        }
        if app.approval_detail_hidden {
            pieces.push(Piece::Owned(detail_lines(approval, width)));
        }
    }

    let current: HashSet<_> = state.messages.iter().map(|m| &m.id).collect();
    app.cache.messages.retain(|id, _| current.contains(id));

    let rows = pieces
        .iter()
        .flat_map(|piece| piece_lines(piece, &app.cache, state));
    let trailing = rows.clone().rev().take_while(|row| row.line.width() == 0).count();
    let total = pieces
        .iter()
        .map(|piece| piece_lines(piece, &app.cache, state).len())
        .sum::<usize>()
        - trailing;
    let max_scroll = total.saturating_sub(height);
    let unclamped = app.scroll;
    app.scroll = app.scroll.min(max_scroll);
    let needs_history = app.wants_history && app.scroll >= max_scroll;
    if needs_history {
        app.history_scroll_extra += unclamped - app.scroll;
    }
    let end = total - app.scroll;
    let start = end.saturating_sub(height);

    let visible = rows.take(end).skip(start).cloned().collect();
    if needs_history {
        app.request_history();
    }
    visible
}

fn approval_title(approval: &Approval, width: usize) -> Vec<row::Row> {
    styled(
        &show_controls(&approval.title),
        Style::new().bold(),
        width,
        "",
        "  ",
    )
}

fn approval_reason(approval: &Approval, width: usize) -> Vec<row::Row> {
    styled(
        &show_controls(&approval.reason),
        Style::new().fg(Color::Yellow),
        width,
        "",
        "",
    )
}

fn detail_lines(approval: &Approval, width: usize) -> Vec<row::Row> {
    let lines = text::plain(&show_controls(&approval.detail));
    let lines = lines.lines().flat_map(|line| {
        let color = match line.as_bytes().first() {
            Some(b'+') => Color::Green,
            Some(b'-') => Color::Red,
            _ => Color::Reset,
        };
        text::wrap_mapped(vec![Span::styled(line.to_owned(), color)], width, "  ", "  ")
            .into_iter()
            .map(row::Row::from)
    });
    lines.collect()
}

fn approval_option_spans(index: usize, label: &'static str, chosen: bool) -> Vec<Span<'static>> {
    let marker = if chosen { "❯" } else { " " };
    let number = format!("{}. ", index + 1);
    vec![
        if chosen {
            Span::styled(format!("{marker} "), Color::Magenta).bold()
        } else {
            Span::styled(format!("{marker} "), DIM)
        },
        if chosen { number.bold() } else { number.dim() },
        if chosen { label.bold() } else { label.into() },
    ]
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

fn options_width(options: &[Vec<Span<'static>>]) -> usize {
    options.iter().map(|spans| spans_width(spans)).sum::<usize>() + 3 * options.len().saturating_sub(1)
}

fn horizontal_options(options: Vec<Vec<Span<'static>>>) -> Line<'static> {
    let mut keys = Vec::new();
    for (index, spans) in options.into_iter().enumerate() {
        if index > 0 {
            keys.push("   ".into());
        }
        keys.extend(spans);
    }
    Line::from(keys)
}

fn packed_options(options: Vec<Vec<Span<'static>>>, width: usize) -> Vec<row::Row> {
    let mut rows = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0;
    for spans in options {
        let option_width = spans_width(&spans);
        if !current.is_empty() && current_width + 3 + option_width > width {
            rows.push(Line::from(mem::take(&mut current)).into());
            current_width = 0;
        }
        if !current.is_empty() {
            current.push("   ".into());
            current_width += 3;
        }
        current_width += option_width;
        current.extend(spans);
    }
    if !current.is_empty() {
        rows.push(Line::from(current).into());
    }
    rows
}

fn approval_option_rows(width: usize, selected: usize) -> Vec<row::Row> {
    let options: Vec<_> = app::APPROVAL_OPTIONS
        .iter()
        .enumerate()
        .map(|(index, (label, _))| approval_option_spans(index, label, index == selected))
        .collect();
    if options_width(&options) <= width {
        return vec![horizontal_options(options).into()];
    }

    const COMPACT_LABELS: [&str; 3] = ["Once", "Always", "Deny"];
    let compact: Vec<_> = COMPACT_LABELS
        .iter()
        .enumerate()
        .map(|(index, label)| approval_option_spans(index, label, index == selected))
        .collect();
    if options_width(&compact) <= width {
        return vec![horizontal_options(compact).into()];
    }
    compact
        .into_iter()
        .map(|spans| Line::from(spans).into())
        .collect()
}

struct ApprovalLines {
    rows: Vec<row::Row>,
    detail_hidden: bool,
    context_hidden: bool,
    critical_visible: bool,
}

fn approval_core_rows(approval: &Approval, more: usize, width: usize, selected: usize) -> usize {
    approval_title(approval, width).len()
        + approval_option_rows(width, selected).len()
        + usize::from(more > 0)
}

fn approval_lines(
    approval: &Approval,
    more: usize,
    width: usize,
    selected: usize,
    max_rows: usize,
) -> ApprovalLines {
    let title = approval_title(approval, width);
    let reason = approval_reason(approval, width);
    let options = approval_option_rows(width, selected);
    let title_total = title.len();
    let options_total = options.len();
    let reason_total = reason.len();

    let mut lines = Vec::new();
    let title_rows = title.len().min(max_rows.saturating_sub(options.len()));
    lines.extend(title.into_iter().take(title_rows));
    let options_rows = options.len().min(max_rows.saturating_sub(lines.len()));
    lines.extend(options.into_iter().take(options_rows));
    if more > 0 && lines.len() < max_rows {
        lines.push(Line::styled(format!("  {more} more waiting"), DIM).into());
    }
    let reason_rows = reason.len().min(max_rows.saturating_sub(lines.len()));
    lines.extend(reason.into_iter().take(reason_rows));

    let detail = detail_lines(approval, width);
    let available = max_rows.saturating_sub(lines.len());
    let preview_rows = MAX_DETAIL_ROWS.min(available);
    let shown = if detail.len() <= preview_rows {
        detail.len()
    } else {
        MAX_DETAIL_ROWS.min(available.saturating_sub(1))
    };
    let hidden = detail.len().saturating_sub(shown);
    lines.extend(detail.into_iter().take(shown));
    if hidden > 0 && lines.len() < max_rows {
        lines.push(
            Line::styled(
                format!("  … {hidden} more lines; all of it is above"),
                Color::Yellow,
            )
            .into(),
        );
    }
    ApprovalLines {
        rows: lines,
        detail_hidden: hidden > 0,
        context_hidden: title_rows < title_total || reason_rows < reason_total,
        critical_visible: options_rows == options_total,
    }
}

/// Returns the rows and, when focused, the one with the cursor.
fn text_input_rows(editor: &editor::Editor, width: usize, focused: bool) -> (Vec<row::Row>, Option<usize>) {
    if !focused {
        return (input_rows(&text::plain(editor.text()), width), None);
    }
    let cursor = editor.cursor().min(editor.text().len());
    let (before, after) = editor.text().split_at(cursor);
    let before = format!("{}▏", text::plain(before));
    let cursor_row = input_rows(&before, width).len() - 1;
    (
        input_rows(&format!("{before}{}", text::plain(after)), width),
        Some(cursor_row),
    )
}

fn input_rows(text: &str, width: usize) -> Vec<row::Row> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        rows.extend(
            text::wrap_mapped(vec![Span::raw(line.to_owned())], width, "  ", "  ")
                .into_iter()
                .map(row::Row::from),
        );
    }
    rows
}

fn choice_option_spans(
    index: usize,
    title: &str,
    description: &str,
    selected: bool,
    cursor: bool,
    focused: bool,
    multi: bool,
) -> Vec<Span<'static>> {
    let marker = if multi {
        if selected { "[x]" } else { "[ ]" }
    } else if selected {
        "(•)"
    } else {
        "( )"
    };
    let mut style = if selected {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    if cursor && focused {
        style = style.add_modifier(Modifier::REVERSED);
    }
    let mut spans = vec![
        Span::styled(
            format!("{marker} "),
            if selected {
                Style::new().fg(Color::Cyan)
            } else {
                DIM
            },
        ),
        Span::styled(format!("{}.", index + 1), DIM),
        Span::styled(format!(" {}", text::plain(title)), style),
    ];
    if !description.is_empty() {
        spans.push(Span::styled(format!("  {}", text::plain(description)), DIM));
    }
    spans
}

fn boolean_rows(value: Option<bool>, focused: bool, width: usize) -> Vec<row::Row> {
    let mut spans = Vec::new();
    for (index, (label, answer)) in [("no", false), ("yes", true)].into_iter().enumerate() {
        if index > 0 {
            spans.push("   ".into());
        }
        let selected = value == Some(answer);
        let mut style = if selected {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        if focused {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        spans.extend([
            Span::styled(
                if selected { "(•) " } else { "( ) " },
                if selected {
                    Style::new().fg(Color::Cyan)
                } else {
                    DIM
                },
            ),
            Span::styled(label, style),
        ]);
    }
    text::wrap_mapped(spans, width, "  ", "  ")
        .into_iter()
        .map(row::Row::from)
        .collect()
}

struct FullFormRows {
    rows: Vec<row::Row>,
    focus_start: usize,
    focus_end: usize,
    cursor_row: Option<usize>,
    tail_start: usize,
    action_start: usize,
    address: Option<(usize, usize)>,
}

fn form_action_rows(form: &form::Form, width: usize) -> Vec<row::Row> {
    let focused = form.focus == form.fields.len();
    let options: Vec<_> = form
        .actions()
        .iter()
        .enumerate()
        .map(|(index, (label, _))| {
            let chosen = focused && form.action == index;
            let style = if chosen {
                Style::new().bold().reversed()
            } else {
                Style::new().fg(Color::DarkGray)
            };
            vec![Span::styled(format!("[ {label} ]"), style)]
        })
        .collect();
    if options_width(&options) <= width {
        return vec![horizontal_options(options).into()];
    }
    packed_options(options, width)
}

fn address_rows(address: &str, width: usize) -> Vec<row::Row> {
    let Ok(url) = Url::parse(address) else {
        return styled(address, Style::new(), width, "", "");
    };
    let host = &url[url::Position::BeforeHost..url::Position::AfterHost];
    let spans = vec![
        Span::styled(url[..url::Position::BeforeHost].to_owned(), DIM),
        Span::styled(host.to_owned(), Style::new().fg(Color::Cyan).bold()),
        Span::raw(url[url::Position::AfterHost..].to_owned()),
    ];
    let mut rows: Vec<row::Row> = text::wrap_mapped(spans, width, "", "")
        .into_iter()
        .map(row::Row::from)
        .collect();
    let warning = Style::new().fg(Color::Yellow);
    if host.split('.').any(|label| label.starts_with("xn--")) {
        rows.extend(styled(
            "This host name can imitate another site. Check who runs it.",
            warning,
            width,
            "",
            "",
        ));
    }
    let local = match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    };
    if url.scheme() == "http" && !local {
        rows.extend(styled("This address is not encrypted.", warning, width, "", ""));
    }
    rows
}

struct FieldRows {
    rows: Vec<row::Row>,
    /// What must stay visible while the field has the focus.
    focus: (usize, usize),
    cursor_row: Option<usize>,
}

fn field_rows(field: &form::Field, focused: bool, width: usize) -> FieldRows {
    let marker = if focused { "❯ " } else { "  " };
    let mut title = vec![Span::styled(
        format!("{}{}", marker, text::plain(&field.title)),
        if focused {
            Style::new().bold()
        } else {
            Style::new()
        },
    )];
    if field.required {
        title.push(Span::styled(" *", Style::new().fg(Color::Yellow)));
    }
    let mut rows: Vec<row::Row> = text::wrap_mapped(title, width, "", "  ")
        .into_iter()
        .map(row::Row::from)
        .collect();
    if !field.description.is_empty() {
        rows.extend(styled(&field.description, DIM, width, "  ", "  "));
    }
    let mut control_focus = None;
    let mut cursor_row = None;
    match &field.control {
        form::Control::Text { editor, .. } => {
            let (input, cursor) = text_input_rows(editor, width, focused);
            cursor_row = cursor.map(|cursor| rows.len() + cursor);
            rows.extend(input);
        }
        form::Control::Boolean { value } => rows.extend(boolean_rows(*value, focused, width)),
        form::Control::Select {
            options,
            cursor,
            selected,
        } => {
            for (option_index, option) in options.iter().enumerate() {
                let option_start = rows.len();
                rows.extend(
                    text::wrap_mapped(
                        choice_option_spans(
                            option_index,
                            &option.title,
                            &option.description,
                            *selected == Some(option_index),
                            *cursor == option_index,
                            focused,
                            false,
                        ),
                        width,
                        "  ",
                        "    ",
                    )
                    .into_iter()
                    .map(row::Row::from),
                );
                if focused && *cursor == option_index {
                    control_focus = Some((option_start, rows.len()));
                }
            }
        }
        form::Control::MultiSelect {
            options,
            cursor,
            selected,
        } => {
            for (option_index, option) in options.iter().enumerate() {
                let option_start = rows.len();
                rows.extend(
                    text::wrap_mapped(
                        choice_option_spans(
                            option_index,
                            &option.title,
                            &option.description,
                            selected.contains(&option_index),
                            *cursor == option_index,
                            focused,
                            true,
                        ),
                        width,
                        "  ",
                        "    ",
                    )
                    .into_iter()
                    .map(row::Row::from),
                );
                if focused && *cursor == option_index {
                    control_focus = Some((option_start, rows.len()));
                }
            }
        }
    }
    rows.push(Line::default().into());
    FieldRows {
        focus: control_focus.unwrap_or((0, rows.len())),
        cursor_row,
        rows,
    }
}

fn full_form_rows(elicitation: &Elicitation, form: &form::Form, more: usize, width: usize) -> FullFormRows {
    let mut rows = styled(&elicitation.message, Style::new().bold(), width, "", "  ");
    rows.push(Line::default().into());
    let mut focus_start = rows.len();
    let mut address = None;
    if let ElicitationMode::Url { url } = &elicitation.mode {
        rows.extend(address_rows(url, width));
        address = Some((focus_start, rows.len()));
        rows.push(Line::default().into());
    }
    let mut focus_end = rows.len();
    let mut cursor_row = None;
    for (index, field) in form.fields.iter().enumerate() {
        let focused = form.focus == index;
        let start = rows.len();
        let shown = field_rows(field, focused, width);
        rows.extend(shown.rows);
        if focused {
            (focus_start, focus_end) = (start + shown.focus.0, start + shown.focus.1);
            cursor_row = shown.cursor_row.map(|row| start + row);
        }
    }
    let action_focused = form.focus == form.fields.len();
    if let Some(address) = address {
        (focus_start, focus_end) = address;
    }
    if more > 0 {
        rows.push(Line::styled(format!("  {more} more waiting"), DIM).into());
    }
    let tail_start = rows.len();
    if let Some(error) = &form.error {
        rows.extend(styled(error, Style::new().fg(Color::Red), width, "", ""));
    }
    let action_start = rows.len();
    rows.extend(form_action_rows(form, width));
    if action_focused && address.is_none() {
        (focus_start, focus_end) = (action_start, rows.len());
    }
    FullFormRows {
        rows,
        focus_start,
        focus_end,
        cursor_row,
        tail_start,
        action_start,
        address,
    }
}

struct ElicitationLines {
    rows: Vec<row::Row>,
    actions_visible: bool,
    critical_visible: bool,
}

fn elicitation_lines(
    elicitation: &Elicitation,
    form: &form::Form,
    more: usize,
    width: usize,
    max_rows: usize,
) -> ElicitationLines {
    let full = full_form_rows(elicitation, form, more, width);
    if full.rows.len() <= max_rows {
        return ElicitationLines {
            rows: full.rows,
            actions_visible: true,
            critical_visible: true,
        };
    }
    let tail_len = full.rows.len() - full.tail_start;
    let action_len = full.rows.len() - full.action_start;
    if max_rows <= tail_len + 1 {
        let rows = if max_rows > tail_len {
            let mut rows = vec![Line::styled("  …", DIM).into()];
            rows.extend(full.rows[full.tail_start..].iter().cloned());
            rows
        } else {
            full.rows[full.rows.len() - max_rows..].to_vec()
        };
        return ElicitationLines {
            rows,
            actions_visible: max_rows >= action_len,
            critical_visible: false,
        };
    }
    let body_capacity = max_rows - tail_len - 1;
    let focus_len = full.focus_end.saturating_sub(full.focus_start).max(1);
    let body_end = full.tail_start;
    let mut start = full
        .focus_start
        .saturating_sub(body_capacity.saturating_sub(focus_len) / 2);
    if let Some(cursor_row) = full.cursor_row {
        start = start.max((cursor_row + 1).saturating_sub(body_capacity));
    }
    start = start.min(body_end.saturating_sub(body_capacity));
    let shown_end = start + body_capacity;
    let mut rows: Vec<row::Row> = full.rows[start..shown_end].to_vec();
    rows.push(Line::styled("  …", DIM).into());
    rows.extend(full.rows[full.tail_start..].iter().cloned());
    let address_cut = full
        .address
        .is_some_and(|(address_start, address_end)| address_start < start || address_end > shown_end);
    ElicitationLines {
        rows,
        actions_visible: true,
        critical_visible: !address_cut,
    }
}

struct HyperlinkRange {
    row: usize,
    from: usize,
    to: usize,
    url: Arc<str>,
}

fn supported_link_target(url: &str) -> bool {
    ["http://", "https://", "ftp://", "mailto:"].iter().any(|prefix| {
        url.len() > prefix.len()
            && url
                .get(..prefix.len())
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case(prefix))
    })
}

fn links_overlap(a: &text::TextLink, b: &text::TextLink) -> bool {
    a.start < b.end && b.start < a.end
}

fn hyperlink_ranges(rows: &[Option<text::CopyText>]) -> Vec<HyperlinkRange> {
    let mut ranges = Vec::new();
    for (row, copy) in rows.iter().enumerate() {
        let Some(copy) = copy else { continue };
        let mut links: Vec<&text::TextLink> = Vec::new();
        for link in &copy.links {
            if !link.url.is_ascii() || !supported_link_target(&link.url) {
                continue;
            }
            // Markdown is nested inside-out: an image inside a link is emitted before the
            // surrounding link. When ranges overlap, the later outer range therefore wins.
            links.retain(|existing| !links_overlap(existing, link));
            links.push(link);
        }
        let generated_width = copy.prefix_width.saturating_sub(copy.copied_prefix_width);
        ranges.extend(links.into_iter().map(|link| HyperlinkRange {
            row,
            from: link.start + generated_width,
            to: link.end + generated_width,
            url: Arc::clone(&link.url),
        }));
    }
    ranges
}

fn mark_hyperlinks(frame: &mut Frame, area: Rect, rows: &[Option<text::CopyText>]) {
    hyperlink::begin_hyperlink_frame();
    for range in hyperlink_ranges(rows) {
        let (row, from, to, url) = (range.row, range.from, range.to, range.url);
        if row >= area.height as usize {
            continue;
        }
        let marker = hyperlink::hyperlink_marker(hyperlink::register_hyperlink(url));
        let y = area.y + row as u16;
        let end = to.min(area.width as usize);
        if end <= from {
            continue;
        }
        let mut skip_until = from;
        for column in from..end {
            if column < skip_until {
                continue;
            }
            let Some(cell) = frame.buffer_mut().cell_mut((area.x + column as u16, y)) else {
                continue;
            };
            let text = cell.symbol().to_owned();
            skip_until = column + text.cell_width().max(1) as usize;
            let mut symbol = text;
            symbol.push_str(&marker);
            cell.set_symbol(&symbol);
        }
    }
}

fn highlight_row(row: row::Row, start_column: usize, end_column: usize) -> Line<'static> {
    let Some(copy) = row.copy else { return row.line };
    let mut spans = Vec::new();
    let mut column = 0;
    for span in row.line.spans {
        for grapheme in span.content.graphemes(true) {
            let width = grapheme.width();
            let next = column + width;
            let copyable = column < copy.copied_prefix_width || column >= copy.prefix_width;
            let selected = copyable && next > start_column && column < end_column;
            let style = if selected {
                span.style.add_modifier(Modifier::REVERSED)
            } else {
                span.style
            };
            spans.push(Span::styled(grapheme.to_owned(), style));
            column = next;
        }
    }
    Line::from(spans)
}

fn status_line(app: &app::App) -> Line<'static> {
    let mut spans = Vec::new();
    match &app.link {
        app::Link::Down(reason) => {
            spans.push(format!("reconnecting: {}", reason.lines().next().unwrap_or("")).red())
        }
        app::Link::Stopped => spans.push("the session was stopped; r starts it again".red()),
        app::Link::Up(_) => {}
    }
    if let Some(live) = &app.live {
        let state = &live.0.state;
        if matches!(app.link, app::Link::Up(_)) {
            spans.push(match live.0.status {
                SessionStatus::Running => format!("{} working", SPINNER[app.frame % SPINNER.len()]).yellow(),
                SessionStatus::WaitingApproval => "? approval".magenta(),
                SessionStatus::WaitingInput => "? input".magenta(),
                SessionStatus::Failed => "journal failed; restart the session".red(),
                SessionStatus::Idle | SessionStatus::Stopped => "idle".green(),
            });
        }
        let usage = state.usage;
        let tokens = |n: u64| {
            if n < 1000 {
                n.to_string()
            } else {
                format!("{:.1}k", n as f64 / 1000.0)
            }
        };
        let input = usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
        for part in [
            state.meta.model.clone().unwrap_or_else(|| "no model".into()),
            state
                .meta
                .effort
                .clone()
                .filter(|effort| effort != "default")
                .map(|effort| format!("effort {effort}"))
                .unwrap_or_default(),
            format!("↑{} ↓{}", tokens(input), tokens(usage.output_tokens)),
            state.meta.cwd.clone(),
            state.title().unwrap_or_default().to_owned(),
        ] {
            if !part.is_empty() {
                spans.push(Span::styled(format!("  {}", text::plain(&part)), DIM));
            }
        }
    }
    if let Some(status) = &app.copy_status {
        spans.push(format!("  {status}").green());
    }
    if app.scroll > 0 {
        spans.push(format!("  ↓ {} lines below", app.scroll).cyan());
    }
    Line::from(spans)
}

pub fn draw(app: &mut app::App, frame: &mut Frame) {
    app.sync_suggestion_selection();
    let area = frame.area();
    let width = area.width.max(4) as usize;
    let (rows, (cursor_row, cursor_column)) = app.editor.layout(width - 2);
    let other_rows = 4;
    let max_input_rows = (area.height as usize).saturating_sub(other_rows).max(1);
    let input_rows = rows.len().min(MAX_INPUT_ROWS).min(max_input_rows);
    let first_row = (cursor_row + 1).saturating_sub(input_rows);

    let approvals = app.live.as_ref().map_or(0, |l| l.0.state.approvals.len());
    let elicitations = app.live.as_ref().map_or(0, |l| l.0.state.elicitations.len());
    let has_approval = app.approval().is_some();
    let active_form = app.elicitation().zip(app.elicitation_form.as_ref());
    let has_form = active_form.is_some();
    let suggestions = app.suggestions();
    let suggestion_rows = if has_approval || has_form {
        0
    } else {
        let available = (area.height as usize).saturating_sub(input_rows + other_rows);
        suggestions.len().min(8).min(available)
    };
    let mut input_height = if has_form { 0 } else { input_rows + 2 };
    let body_and_status_rows = 2;
    if let Some(approval) = app.approval() {
        let core_rows = approval_core_rows(approval, approvals - 1, width - 4, app.approval_choice);
        let available = (area.height as usize).saturating_sub(input_height + body_and_status_rows);
        if available < core_rows + 2 {
            input_height = 0;
        }
    }
    let max_panel_rows = (area.height as usize).saturating_sub(input_height + body_and_status_rows);
    let max_panel_content_rows = max_panel_rows.saturating_sub(2);
    let approval_layout = app.approval().map(|approval| {
        approval_lines(
            approval,
            approvals - 1,
            width - 4,
            app.approval_choice,
            max_panel_content_rows,
        )
    });
    let form_layout = active_form.map(|(elicitation, form)| {
        elicitation_lines(
            elicitation,
            form,
            elicitations - 1,
            width - 4,
            max_panel_content_rows,
        )
    });
    app.approval_detail_hidden = approval_layout.as_ref().is_some_and(|l| l.detail_hidden);
    app.approval_context_hidden = approval_layout.as_ref().is_some_and(|l| l.context_hidden);
    app.approval_interactive = approval_layout.as_ref().is_some_and(|l| l.critical_visible);
    app.form_interactive = form_layout.as_ref().is_some_and(|l| l.actions_visible);
    app.form_incomplete = form_layout.as_ref().is_some_and(|l| !l.critical_visible);
    let has_panel = has_approval || has_form;
    let panel = approval_layout
        .map(|layout| (" Allow this? (↑/↓, Enter) ", layout.rows))
        .or(form_layout.map(|layout| {
            (
                " Answer (↑/↓ fields, Space select, Enter submit, Esc cancel) ",
                layout.rows,
            )
        }))
        .filter(|(_, rows)| !rows.is_empty());
    let panel_rows = panel.as_ref().map_or(0, |(_, rows)| rows.len() + 2);
    let [body, panel_area, input, hints, status] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(panel_rows as u16),
        Constraint::Length(input_height as u16),
        Constraint::Length(suggestion_rows as u16),
        Constraint::Length(1),
    ])
    .areas(area);

    let height = body.height as usize;
    app.height = height;
    app.width = width;
    let visible = transcript_window(app, width, height);
    app.copy_rows = visible.iter().map(|row| row.copy.clone()).collect();
    let selection = app.selection.map(|selection| selection.ordered());
    let visible_lines: Vec<_> = visible
        .into_iter()
        .enumerate()
        .map(|(row_index, row)| {
            let Some(((start_row, start_column), (end_row, end_column))) = selection else {
                return row.line;
            };
            if !(start_row..=end_row).contains(&row_index) {
                return row.line;
            }
            let start = if row_index == start_row { start_column } else { 0 };
            let end = if row_index == end_row {
                end_column.saturating_add(1)
            } else {
                usize::MAX
            };
            highlight_row(row, start, end)
        })
        .collect();
    frame.render_widget(Paragraph::new(visible_lines), body);
    mark_hyperlinks(frame, body, &app.copy_rows);

    if let Some((title, rows)) = panel {
        let border = Border::bordered().title(title).border_style(Color::Magenta);
        let lines: Vec<_> = rows.into_iter().map(|row| row.line).collect();
        frame.render_widget(Paragraph::new(lines).block(border), panel_area);
    }

    let shown: Vec<_> = rows[first_row..first_row + input_rows]
        .iter()
        .map(|r| Line::raw(r.clone()))
        .collect();
    let border = Border::new().borders(Borders::TOP | Borders::BOTTOM);
    frame.render_widget(Paragraph::new(shown).block(border.border_style(DIM)), input);

    let selected = app.selected_suggestion();
    let visible_rows = hints.height as usize;
    let first = selected
        .saturating_sub(visible_rows / 2)
        .min(suggestions.len().saturating_sub(visible_rows));
    let hint_lines = suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(visible_rows)
        .map(|(i, c)| {
            let chosen = i == selected;
            let name = format!("/{:<12}", c.name);
            Line::from(vec![
                if chosen {
                    "→ ".cyan().bold()
                } else {
                    Span::raw("  ")
                },
                if chosen { name.cyan().bold() } else { name.cyan() },
                Span::styled(c.description.clone(), DIM),
            ])
        });
    frame.render_widget(Paragraph::new(hint_lines.collect::<Vec<_>>()), hints);
    frame.render_widget(Paragraph::new(status_line(app)), status);

    let current_model = app
        .live
        .as_ref()
        .and_then(|l| l.0.state.meta.model.as_deref())
        .map(str::to_owned);
    match &mut app.overlay {
        None if !has_panel => frame.set_cursor_position(Position::new(
            input.x + cursor_column as u16,
            input.y + 1 + (cursor_row - first_row) as u16,
        )),
        None => {}
        Some(overlay) => draw_overlay(overlay, current_model.as_deref(), frame, area),
    }
}

fn draw_overlay(overlay: &mut app::Overlay, current_model: Option<&str>, frame: &mut Frame, area: Rect) {
    let (title, header, lines, selected) = match &*overlay {
        app::Overlay::Help { .. } => {
            let keys = KEYS
                .iter()
                .map(|(key, what)| Line::from(vec![format!("{key:<20}").bold(), (*what).into()]));
            (" Keys ", None, keys.collect::<Vec<_>>(), 0)
        }
        app::Overlay::Sessions { list, selected } => {
            let lines = list.iter().enumerate().map(|(i, s)| {
                let status = match s.status {
                    SessionStatus::Idle => "idle".green(),
                    SessionStatus::Running => "running".yellow(),
                    SessionStatus::WaitingApproval => "approval".magenta(),
                    SessionStatus::WaitingInput => "input".magenta(),
                    SessionStatus::Failed => "failed".red(),
                    SessionStatus::Stopped => Span::styled("stopped", DIM),
                };
                let padding = " ".repeat(10 - status.content.width());
                let title = text::plain(s.meta.title.as_deref().unwrap_or("(untitled)"));
                let line = Line::from(vec![
                    status,
                    padding.into(),
                    title.into(),
                    Span::styled(format!("  {}", s.meta.cwd), DIM),
                ]);
                if i == *selected { line.reversed() } else { line }
            });
            (" Sessions ", None, lines.collect(), *selected)
        }
        app::Overlay::Models {
            list,
            query,
            selected,
            loading,
        } => {
            let filter = if query.is_empty() {
                Line::from(vec![
                    Span::styled("filter: ", DIM),
                    Span::styled("type to filter, Enter to select, Esc to cancel", DIM),
                ])
            } else {
                Line::from(vec![Span::styled("filter: ", DIM), Span::raw(text::plain(query))])
            };
            let visible = app::filtered_models(list, query);
            let mut lines: Vec<_> = visible
                .iter()
                .enumerate()
                .map(|(i, model)| {
                    let mut spans = vec![Span::raw(text::plain(model))];
                    if current_model == Some(*model) {
                        spans.push(Span::styled("  (current)", DIM));
                    }
                    let line = Line::from(spans);
                    if i == *selected { line.reversed() } else { line }
                })
                .collect();
            if *loading {
                lines.push(Line::styled("loading models…", DIM));
            } else if lines.is_empty() {
                let empty = if query.is_empty() {
                    "no models available"
                } else {
                    "no matching models"
                };
                lines.push(Line::styled(empty, DIM));
            }
            (" Models ", Some(filter), lines, *selected)
        }
    };
    let header_rows = usize::from(header.is_some());
    let width = area.width.saturating_sub(4).min(100);
    let height = ((lines.len() + header_rows) as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(3);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    let visible = (height as usize - 2).saturating_sub(header_rows);
    let max_skip = lines.len().saturating_sub(visible);
    let skip = match overlay {
        app::Overlay::Help { scroll } => {
            *scroll = (*scroll).min(max_skip);
            *scroll
        }
        app::Overlay::Sessions { .. } | app::Overlay::Models { .. } => {
            (selected + 1).saturating_sub(visible).min(max_skip)
        }
    };
    frame.render_widget(Clear, popup);
    let mut rendered = Vec::with_capacity(header_rows + visible);
    if let Some(header) = header {
        rendered.push(header);
    }
    rendered.extend(lines.into_iter().skip(skip));
    frame.render_widget(
        Paragraph::new(Text::from(rendered)).block(Border::bordered().title(title)),
        popup,
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{approval_lines, draw, elicitation_lines, form_action_rows, highlight_row, hyperlink_ranges};
    use crate::app;
    use crate::app::Selection;
    use crate::connection;
    use crate::form;
    use crate::hyperlink;
    use crate::markdown;
    use crate::row;
    use crate::text;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        buffer::Cell,
        layout::Position,
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };
    use rholet_client::{RpcClient, Wire};
    use rholet_protocol::{
        Approval, Elicitation, EventEnvelope, SessionMeta, SessionState, SessionStatus, SessionSummary,
        Snapshot,
    };
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;
    use unicode_width::UnicodeWidthStr;

    pub(crate) struct Fixture {
        pub(crate) app: app::App,
        pub(crate) terminal: Terminal<TestBackend>,
        seq: u64,
        pub(crate) server: Wire,
        pub(crate) _inbox: UnboundedReceiver<connection::Message>,
    }

    impl Fixture {
        pub(crate) async fn new(width: u16, height: u16) -> Self {
            let (connection, inbox) = connection::tests::detached();
            let (near, mut server) = Wire::pair();
            let (rpc, _) = RpcClient::new(near);
            let mut app = app::App::new(connection);
            let state = SessionState::new(SessionMeta {
                id: "s".into(),
                cwd: "/work".into(),
                created_at: 0,
                title: None,
                model: Some("p/m".into()),
                effort: None,
                model_from_config: None,
                effort_from_config: None,
                parent: None,
                depth: 0,
            });
            let snapshot = Snapshot {
                seq: 0,
                status: SessionStatus::Idle,
                state,
                has_history: false,
                history_before: None,
            };
            app.on_message(connection::Message::Snapshot(Box::new(snapshot), rpc));
            assert!(server.rx.recv().await.unwrap().contains("command.list"));
            let terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            Self {
                app,
                terminal,
                seq: 0,
                server,
                _inbox: inbox,
            }
        }

        pub(crate) fn event(&mut self, event: Value) {
            self.seq += 1;
            let event = EventEnvelope {
                seq: self.seq,
                at: 0,
                event: serde_json::from_value(event).unwrap(),
            };
            self.app.on_message(connection::Message::Event(event));
        }

        pub(crate) fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
            self.app.on_terminal(Event::Key(KeyEvent::new(code, modifiers)));
        }

        pub(crate) fn type_text(&mut self, text: &str) {
            text.chars()
                .for_each(|c| self.key(KeyCode::Char(c), KeyModifiers::NONE));
        }

        pub(crate) fn screen(&mut self) -> String {
            self.terminal.draw(|frame| draw(&mut self.app, frame)).unwrap();
            let buffer = self.terminal.backend().buffer();
            let rows = buffer.content().chunks(buffer.area.width as usize);
            let rows = rows.map(|r| {
                r.iter()
                    .map(|c| c.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            });
            rows.collect::<Vec<_>>().join("\n")
        }

        pub(crate) async fn request(&mut self) -> Value {
            serde_json::from_str(&self.server.rx.recv().await.unwrap()).unwrap()
        }
    }

    pub(crate) fn message(id: &str, role: &str, blocks: Value) -> Value {
        json!({"type": "message.finished", "message": {"id": id, "role": role, "blocks": blocks, "created_at": 1}})
    }

    #[tokio::test]
    async fn shows_the_conversation_with_tools_inline() {
        let mut f = Fixture::new(44, 14).await;
        f.event(message(
            "1",
            "user",
            json!([{"type": "text", "text": "list the files please"}]),
        ));
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": "Looking."}, {"type": "tool_call", "id": "c", "name": "ls", "input": {}}]),
        ));
        let run = json!({"call_id": "c", "name": "ls", "input": {}, "title": "ls .", "status": "running"});
        f.event(json!({"type": "tool.started", "run": run}));
        let content = json!([{"type": "text", "text": "a\nb"}]);
        f.event(json!({"type": "tool.finished", "call_id": "c", "status": "completed", "content": content}));
        assert_eq!(
            f.screen(),
            "› list the files please\n\nLooking.\n\n✓ ls .\n    a\n    b\n\n\n\n\
             ────────────────────────────────────────────\n\n\
             ────────────────────────────────────────────\n\
             idle  p/m  ↑0 ↓0  /work"
        );
    }

    #[test]
    fn hyperlinks_keep_their_target_across_display_wrapping() {
        let url = "https://example.com/a/rather/long/path";
        let text = format!("see {url} now");
        let rows: Vec<_> = text::wrap_mapped(vec![Span::raw(text)], 24, "", "")
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(ranges.len() > 1);
        assert!(ranges.iter().all(|range| range.url.as_ref() == url));
        assert!(ranges.windows(2).all(|pair| pair[0].row + 1 == pair[1].row));
        assert_eq!(
            ranges.iter().map(|range| range.to - range.from).sum::<usize>(),
            url.width()
        );
    }

    #[test]
    fn hyperlinks_start_after_generated_prefixes() {
        let rows = vec![Some(text::CopyText {
            prefix_width: 4,
            copied_prefix_width: 2,
            continuation: false,
            leading: String::new(),
            text: "  https://example.com".into(),
            links: vec![text::TextLink {
                start: 2,
                end: 21,
                url: "https://example.com".into(),
            }],
        })];
        let ranges = hyperlink_ranges(&rows);
        assert_eq!((ranges[0].from, ranges[0].to), (4, 23));
    }

    #[test]
    fn links_clipped_by_the_window_keep_their_complete_target() {
        let url = "https://example.com/a/rather/long/path";
        let wrapped: Vec<_> = text::wrap_mapped(vec![Span::raw(format!("see {url} now"))], 24, "", "")
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        for rows in [
            wrapped.iter().take(1).cloned().collect::<Vec<_>>(),
            wrapped.iter().skip(1).cloned().collect(),
        ] {
            let ranges = hyperlink_ranges(&rows);
            assert!(!ranges.is_empty());
            assert!(ranges.iter().all(|range| range.url.as_ref() == url));
        }
    }

    #[tokio::test]
    async fn rendered_links_are_osc8_hyperlinks_across_wrapping() {
        let mut f = Fixture::new(24, 8).await;
        let url = "https://example.com/a/rather/long/path";
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": format!("see {url} now")}]),
        ));
        f.terminal.draw(|frame| draw(&mut f.app, frame)).unwrap();
        let cells = f.terminal.backend().buffer().content();
        let starts: Vec<_> = cells
            .iter()
            .filter(|cell| hyperlink::is_hyperlink_marked(cell.symbol()))
            .collect();
        assert!(starts.len() > 1);
        assert!(cells.iter().all(|cell| !cell.symbol().contains(url)));
    }

    #[tokio::test]
    async fn wide_link_characters_do_not_emit_a_linked_trailing_blank() {
        let mut f = Fixture::new(40, 8).await;
        let url = "https://example.com";
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": format!("[あ]({url})")}]),
        ));
        let frame = f.terminal.draw(|frame| draw(&mut f.app, frame)).unwrap();
        let cells = frame.buffer.content();
        let wide = cells
            .iter()
            .position(|cell| hyperlink::is_hyperlink_marked(cell.symbol()) && cell.symbol().contains('あ'))
            .expect("the wide character is linked");
        assert_eq!(cells[wide].symbol().width(), 2);
        assert!(!hyperlink::is_hyperlink_marked(cells[wide + 1].symbol()));
    }

    #[tokio::test]
    async fn selected_links_keep_exact_highlighting() {
        let mut f = Fixture::new(24, 8).await;
        let url = "https://example.com/a/rather/long/path";
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": format!("see {url} now")}]),
        ));
        f.terminal.draw(|frame| draw(&mut f.app, frame)).unwrap();
        let ranges = hyperlink_ranges(&f.app.copy_rows);
        let (row, from) = (ranges[0].row, ranges[0].from);
        f.app.selection = Some(Selection {
            anchor: (row, from),
            head: (row, from + 2),
        });
        f.terminal.draw(|frame| draw(&mut f.app, frame)).unwrap();
        let cells = f.terminal.backend().buffer().content();
        let starts = cells
            .iter()
            .filter(|cell| hyperlink::is_hyperlink_marked(cell.symbol()))
            .count();
        assert!(starts > ranges.len());
    }

    #[test]
    fn markdown_links_keep_punctuation_that_is_part_of_the_destination() {
        let url = "https://example.com/a.";
        let rows: Vec<_> = markdown::markdown_mapped(&format!("[docs]({url})"), 20, Style::new())
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(!ranges.is_empty());
        assert!(ranges.iter().all(|range| range.url.as_ref() == url));
    }

    #[test]
    fn markdown_link_metadata_does_not_change_bare_urls_on_the_same_line() {
        let rows: Vec<_> = markdown::markdown_mapped(
            "bare https://example.com/a. [docs](https://example.com/a.)",
            80,
            Style::new(),
        )
        .into_iter()
        .map(|mapped| Some(mapped.copy))
        .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(
            ranges
                .iter()
                .any(|range| range.url.as_ref() == "https://example.com/a")
        );
        assert!(
            ranges
                .iter()
                .any(|range| range.url.as_ref() == "https://example.com/a.")
        );
    }

    #[test]
    fn linked_images_open_the_outer_link_destination() {
        let image = "https://example.com/image.png";
        let outer = "https://example.com/page";
        let rows: Vec<_> =
            markdown::markdown_mapped(&format!("[![alt]({image})]({outer})"), 120, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(ranges.iter().any(|range| range.url.as_ref() == outer));
        assert!(ranges.iter().all(|range| range.url.as_ref() != image));
    }

    #[test]
    fn multiline_linked_images_open_the_outer_link_destination() {
        let image = "https://example.com/image.png";
        let outer = "https://example.com/page";
        let rows: Vec<_> =
            markdown::markdown_mapped(&format!("[![alt]({image})\ntext]({outer})"), 120, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(
            ranges
                .iter()
                .any(|range| range.row == 0 && range.url.as_ref() == outer)
        );
        assert!(
            ranges
                .iter()
                .any(|range| range.row == 1 && range.url.as_ref() == outer)
        );
        assert!(ranges.iter().all(|range| range.url.as_ref() != image));
    }

    #[test]
    fn relative_link_labels_do_not_fall_back_to_bare_urls() {
        let rows: Vec<_> =
            markdown::markdown_mapped("[https://example.com/label](relative/page)", 120, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
        assert!(hyperlink_ranges(&rows).is_empty());
    }

    #[test]
    fn images_inside_relative_links_keep_their_exact_image_url() {
        let image = "https://example.com/image.";
        let rows: Vec<_> =
            markdown::markdown_mapped(&format!("[![alt]({image})](relative/page)"), 120, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(ranges.iter().any(|range| range.url.as_ref() == image));
    }

    #[test]
    fn markdown_table_links_keep_their_exact_destination() {
        let url = "https://example.com/a.";
        let rows: Vec<_> =
            markdown::markdown_mapped(&format!("| link |\n| --- |\n| [docs]({url}) |"), 80, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
        let ranges = hyperlink_ranges(&rows);
        assert!(!ranges.is_empty());
        assert!(ranges.iter().all(|range| range.url.as_ref() == url));
    }

    #[test]
    fn hyperlinks_do_not_include_markdown_closing_punctuation() {
        let rows: Vec<_> = text::wrap_mapped(
            vec![Span::raw("docs (https://example.com/a).".to_owned())],
            80,
            "",
            "",
        )
        .into_iter()
        .map(|mapped| Some(mapped.copy))
        .collect();
        let ranges = hyperlink_ranges(&rows);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].url.as_ref(), "https://example.com/a");

        let rows: Vec<_> = text::wrap_mapped(
            vec![Span::raw("https://example.com/a_(b)".to_owned())],
            80,
            "",
            "",
        )
        .into_iter()
        .map(|mapped| Some(mapped.copy))
        .collect();
        assert_eq!(
            hyperlink_ranges(&rows)[0].url.as_ref(),
            "https://example.com/a_(b)"
        );
    }

    #[test]
    fn highlight_marks_only_copyable_cells() {
        let row = row::Row {
            line: Line::from("    abc"),
            copy: Some(text::CopyText {
                prefix_width: 4,
                copied_prefix_width: 0,
                continuation: false,
                leading: String::new(),
                text: "abc".into(),
                links: Vec::new(),
            }),
        };
        let line = highlight_row(row, 0, usize::MAX);
        let reversed: Vec<_> = line
            .spans
            .iter()
            .map(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(reversed, [false, false, false, false, true, true, true]);
    }

    #[tokio::test]
    async fn selection_copies_logical_lines_without_display_wrapping() {
        let mut f = Fixture::new(20, 10).await;
        let text = "alpha beta gamma delta epsilon";
        f.event(message("1", "assistant", json!([{"type": "text", "text": text}])));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (0, 0),
            head: (1, 12),
        });
        assert_eq!(f.app.selected_text(), text);

        f.app.selection = Some(Selection {
            anchor: (1, 4),
            head: (0, 6),
        });
        assert_eq!(f.app.selected_text(), "beta gamma delta");
    }

    #[tokio::test]
    async fn a_truncated_running_tool_output_starts_a_new_copied_line() {
        let mut f = Fixture::new(20, 12).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "tool_call", "id": "c", "name": "run", "input": {}}]),
        ));
        let run =
            json!({"call_id": "c", "name": "run", "input": {}, "title": "run tool", "status": "running"});
        f.event(json!({"type": "tool.started", "run": run}));
        f.event(json!({"type": "tool.output", "call_id": "c", "text": "x".repeat(110)}));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (0, 0),
            head: (1, 5),
        });
        assert!(
            f.app.selected_text().starts_with("run tool\n"),
            "{}",
            f.app.selected_text()
        );
    }

    #[tokio::test]
    async fn selection_keeps_source_indentation_in_markdown_text() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "hello\n    indented"}]),
        ));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (1, 0),
            head: (1, 11),
        });
        assert_eq!(f.app.selected_text(), "    indented");
    }

    #[tokio::test]
    async fn a_reply_can_start_with_indented_code() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "\n    ---\n    a: 1\n"}]),
        ));
        assert!(f.screen().starts_with("  ---\n  a: 1\n"));
    }

    #[tokio::test]
    async fn selection_keeps_wide_source_indentation() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "hello\n　indented"}]),
        ));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (1, 0),
            head: (1, 10),
        });
        assert_eq!(f.app.selected_text(), "　indented");
    }

    #[tokio::test]
    async fn dragging_into_the_blank_below_copies_through_the_last_line() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "last line"}]),
        ));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (0, 0),
            head: (5, 1),
        });
        assert_eq!(f.app.selected_text(), "last line");
    }

    #[tokio::test]
    async fn selection_keeps_real_newlines() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "first\nsecond"}]),
        ));
        f.screen();
        f.app.selection = Some(Selection {
            anchor: (0, 0),
            head: (1, 5),
        });
        assert_eq!(f.app.selected_text(), "first\nsecond");
    }

    #[tokio::test]
    async fn approval_shortcuts_move_the_selection_without_submitting() {
        let mut f = Fixture::new(60, 20).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        let screen = f.screen();
        assert!(
            screen.contains("Allow this?") && screen.contains("write x") && screen.contains("+new"),
            "{screen}"
        );
        f.key(KeyCode::Char('2'), KeyModifiers::NONE);
        assert!(f.screen().contains("❯ 2. Always allow"));
        assert!(f.server.rx.try_recv().is_err());
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
        assert_eq!(
            request["params"],
            json!({"approval_id": "a1", "decision": "allow_always"})
        );
    }

    #[tokio::test]
    async fn modified_enter_does_not_answer_an_approval() {
        let mut f = Fixture::new(60, 20).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::ALT);
        assert!(f.server.rx.try_recv().is_err());
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
        assert_eq!(
            request["params"],
            json!({"approval_id": "a1", "decision": "allow"})
        );
    }

    #[tokio::test]
    async fn a_stopped_session_hides_a_stale_approval_and_can_restart() {
        let mut f = Fixture::new(60, 20).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        assert!(f.screen().contains("Allow this?"));
        f.app.on_message(connection::Message::Stopped);
        assert!(matches!(f.app.link, app::Link::Stopped));
        assert!(!f.screen().contains("Allow this?"));
        f.key(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(f.app.link, app::Link::Down(_)));
    }

    #[tokio::test]
    async fn a_stopped_session_does_not_lose_a_draft_on_enter() {
        let mut f = Fixture::new(60, 20).await;
        f.type_text("keep this draft");
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        f.app.on_message(connection::Message::Stopped);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(f.app.editor.text(), "keep this draft");
        assert!(f.server.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_draft_is_kept_but_not_sent_while_an_approval_is_open() {
        let mut f = Fixture::new(60, 20).await;
        f.type_text("2 please handle this");
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        f.screen();
        f.type_text("x");
        assert_eq!(f.app.editor.text(), "2 please handle this");
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
        assert_eq!(f.app.editor.text(), "2 please handle this");
    }

    #[tokio::test]
    async fn an_existing_slash_draft_does_not_capture_approval_keys() {
        let mut f = Fixture::new(60, 20).await;
        f.type_text("/suspend");
        f.event(json!({"type": "turn.started", "turn_id": "t"}));
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        f.screen();
        f.key(KeyCode::Esc, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.cancel"));
        assert_eq!(f.app.editor.text(), "/suspend");
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("approval.respond"));
        assert_eq!(f.app.editor.text(), "/suspend");
    }

    #[tokio::test]
    async fn suspend_can_be_typed_while_an_approval_is_open() {
        let mut f = Fixture::new(60, 20).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        f.screen();
        f.type_text("/suspend");
        assert_eq!(f.app.editor.text(), "/suspend");
        assert_eq!(f.app.approval_choice, 0);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.app.quit);
        assert!(f.server.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_approval_is_chosen_with_arrows_and_enter() {
        let mut f = Fixture::new(60, 24).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        let screen = f.screen();
        assert!(
            screen.contains("Allow this? (↑/↓, Enter)")
                && screen.contains("❯ 1. Allow once")
                && screen.contains("2. Always allow")
                && screen.contains("3. Deny"),
            "{screen}"
        );
        f.key(KeyCode::Down, KeyModifiers::NONE);
        assert!(f.screen().contains("❯ 2. Always allow"));
        f.key(KeyCode::Down, KeyModifiers::NONE);
        assert!(f.screen().contains("❯ 3. Deny"));
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
        assert_eq!(
            request["params"],
            json!({"approval_id": "a1", "decision": "deny"})
        );
    }

    #[tokio::test]
    async fn a_hidden_approval_cannot_be_confirmed() {
        let mut f = Fixture::new(40, 3).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        let screen = f.screen();
        assert!(!screen.contains("1. Once"), "{screen}");
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.server.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_short_terminal_can_answer_a_visible_approval() {
        let mut f = Fixture::new(40, 6).await;
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": "+new", "created_at": 1}}));
        let screen = f.screen();
        assert!(
            screen.contains("write x") && screen.contains("1. Once") && screen.contains("3. Deny"),
            "{screen}"
        );
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
    }

    #[tokio::test]
    async fn a_long_title_can_be_answered_when_all_choices_are_visible() {
        let mut f = Fixture::new(30, 8).await;
        let title = "write a file with a very long explanatory title";
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": title, "detail": "+new", "created_at": 1}}));
        let screen = f.screen();
        assert!(f.app.approval_context_hidden, "{screen}");
        assert!(
            screen.contains("1. Once") && screen.contains("3. Deny"),
            "{screen}"
        );
        f.app.approval_seen.as_mut().unwrap().1 = 0;
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "approval.respond");
    }

    #[tokio::test]
    async fn a_hidden_approval_reason_can_be_scrolled_in_the_transcript() {
        let mut f = Fixture::new(30, 8).await;
        let reason = (1..=4).map(|i| format!("why {i}")).collect::<Vec<_>>().join("\n");
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "reason": reason, "detail": "+new", "created_at": 1}}));
        let mut seen = f.screen();
        assert!(f.app.approval_context_hidden);
        for _ in 0..6 {
            f.key(KeyCode::PageUp, KeyModifiers::NONE);
            seen.push_str(&f.screen());
        }
        for i in 1..=4 {
            assert!(seen.contains(&format!("why {i}")), "{seen}");
        }
    }

    #[tokio::test]
    async fn approval_choices_stay_visible_in_a_short_terminal() {
        let mut f = Fixture::new(40, 8).await;
        let detail = (0..30)
            .map(|i| format!("+line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        f.event(json!({"type": "approval.requested", "approval": {
            "id": "a1", "title": "write x", "detail": detail, "created_at": 1}}));
        let screen = f.screen();
        assert!(
            screen.contains("1. Once") && screen.contains("2. Always") && screen.contains("3. Deny"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn a_long_change_can_be_read_in_full_before_it_is_allowed() {
        let mut f = Fixture::new(40, 30).await;
        let detail = (0..60)
            .map(|i| format!("+line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let approval = json!({"id": "a1", "title": "write x", "detail": detail, "created_at": 1});
        f.event(json!({"type": "approval.requested", "approval": approval}));
        let mut seen = f.screen();
        assert!(
            seen.contains("44 more lines; all of it is above")
                && seen.contains("1. Once")
                && seen.contains("3. Deny"),
            "{seen}"
        );
        for _ in 0..20 {
            f.key(KeyCode::PageUp, KeyModifiers::NONE);
            seen.push_str(&f.screen());
        }
        assert!((0..60).all(|i| seen.contains(&format!("+line{i}"))));
    }

    #[tokio::test]
    async fn enter_sends_and_a_lost_connection_keeps_the_text() {
        let mut f = Fixture::new(40, 10).await;
        f.type_text("hi");
        f.key(KeyCode::Enter, KeyModifiers::ALT);
        f.type_text("there");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(
            (&request["method"], &request["params"]["text"]),
            (&json!("session.prompt"), &json!("hi\nthere"))
        );
        f.app.on_message(connection::Message::Disconnected("gone".into()));
        f.type_text("later");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(f.app.editor.text(), "later");
        assert!(f.screen().contains("reconnecting: gone"));
    }

    #[tokio::test]
    async fn scrolling_stays_within_the_conversation() {
        let mut f = Fixture::new(20, 8).await;
        let text = (0..20).map(|i| format!("- n{i}")).collect::<Vec<_>>().join("\n");
        f.event(message("1", "assistant", json!([{"type": "text", "text": text}])));
        assert!(f.screen().starts_with("• n16\n• n17\n• n18\n• n19\n"));
        (0..9).for_each(|_| f.key(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(f.screen().starts_with("• n0\n"));
        f.key(KeyCode::PageDown, KeyModifiers::NONE);
        assert!(f.screen().starts_with("• n4\n"));
    }

    #[tokio::test]
    async fn scrolling_to_the_top_loads_older_history() {
        let mut f = Fixture::new(40, 12).await;
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": "current answer"}]),
        ));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.history"));
        assert_eq!(request["params"]["before"], json!("2"));
        f.server
            .tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "messages": [{"id": "1", "role": "user", "blocks": [{"type": "text", "text": "older question"}], "created_at": 0}],
                        "tools": [],
                        "has_more": false
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        assert!(matches!(message, connection::Message::History { .. }));
        f.app.on_message(message);
        let screen = f.screen();
        assert!(
            screen.contains("older question") && screen.contains("current answer"),
            "{screen}"
        );
        assert!(!f.app.has_history);
    }

    #[tokio::test]
    async fn a_loaded_history_page_moves_the_view_by_the_scrolled_amount() {
        let mut f = Fixture::new(40, 12).await;
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": "current answer"}]),
        ));
        f.app.has_history = true;
        f.app.history_before = Some("2".into());
        f.screen();
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        let request = f.request().await;
        let older = (0..20).map(|i| format!("old{i}")).collect::<Vec<_>>().join("\n");
        f.server
            .tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "messages": [{"id": "1", "role": "assistant", "blocks": [{"type": "text", "text": older}], "created_at": 0}],
                        "tools": [],
                        "has_more": false
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        f.app.on_message(message);
        let screen = f.screen();
        assert!(screen.contains("old7"), "{screen}");
        assert!(!screen.contains("old0"), "{screen}");
    }

    #[tokio::test]
    async fn commands_are_suggested_and_completed() {
        let mut f = Fixture::new(50, 14).await;
        let command = json!({"name": "model", "description": "Pick a model", "plugin": "commands"});
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(json!([command])).unwrap(),
        ));
        f.type_text("/mo");
        assert!(f.screen().contains("/model       Pick a model"));
        f.key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(f.app.editor.text(), "/model ");
        f.app.editor.clear();
        f.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(f.app.quit);
    }

    #[tokio::test]
    async fn a_selected_plugin_command_wins_over_a_same_named_local_command() {
        let mut f = Fixture::new(50, 14).await;
        let commands = json!([{"name": "quit", "description": "Skill quit", "plugin": "skills"}]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/quit");

        let suggestions = f.app.suggestions();
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].plugin, "rh");
        assert_eq!(suggestions[1].plugin, "skills");
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.prompt"));
        assert_eq!(request["params"]["text"], json!("/quit "));
    }

    #[tokio::test]
    async fn a_tab_completed_plugin_command_still_wins_after_the_menu_closes() {
        let mut f = Fixture::new(50, 14).await;
        let commands = json!([{"name": "quit", "description": "Skill quit", "plugin": "skills"}]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/quit");
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Tab, KeyModifiers::NONE);
        assert!(f.app.suggestions().is_empty());

        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.prompt"));
        assert_eq!(request["params"]["text"], json!("/quit "));
    }

    #[tokio::test]
    async fn changed_commands_are_fetched_again() {
        let mut f = Fixture::new(50, 14).await;
        f.event(json!({"type": "commands.changed"}));
        let request = f.request().await;
        assert_eq!(request["method"], json!("command.list"));
    }

    #[tokio::test]
    async fn shift_tab_cycles_effort() {
        let mut f = Fixture::new(50, 14).await;
        f.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.update"));
        assert_eq!(request["params"]["effort"], json!("none"));

        f.event(json!({"type": "session.updated", "effort": "none"}));
        assert!(f.screen().contains("effort none"));
        f.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        let request = f.request().await;
        assert_eq!(request["params"]["effort"], json!("minimal"));
    }

    #[tokio::test]
    async fn shift_tab_uses_the_provider_effort_rotation() {
        let mut f = Fixture::new(50, 14).await;
        f.app.live.as_mut().unwrap().0.state.meta.model = Some("anthropic/test".into());
        f.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        let request = f.request().await;
        assert_eq!(request["params"]["effort"], json!("low"));
    }

    #[tokio::test]
    async fn quit_shuts_down_the_session_and_leaves_after_the_reply() {
        let mut f = Fixture::new(50, 14).await;
        f.type_text("/quit");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.shutdown"));
        assert!(!f.app.quit);
        f.server
            .tx
            .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": null}).to_string())
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        assert!(matches!(message, connection::Message::Shutdown));
        f.app.on_message(message);
        assert!(f.app.quit);
    }

    #[tokio::test]
    async fn reload_calls_config_reload_and_reports_completion() {
        let mut f = Fixture::new(50, 14).await;
        f.type_text("/reload");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("config.reload"));
        f.server
            .tx
            .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": null}).to_string())
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        assert!(matches!(message, connection::Message::Output(ref text) if text == "configuration reloaded"));
        f.app.on_message(message);
        assert!(f.screen().contains("configuration reloaded"));
    }

    #[tokio::test]
    async fn suspend_leaves_without_stopping_the_session() {
        let mut f = Fixture::new(50, 14).await;
        f.type_text("/suspend");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.app.quit);
        assert!(f.server.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn command_suggestions_are_selected_with_up_and_down() {
        let mut f = Fixture::new(50, 14).await;
        let commands = json!([
            {"name": "aaa", "description": "First", "plugin": "commands"},
            {"name": "zzz", "description": "Last", "plugin": "commands"}
        ]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/");
        assert_eq!(f.app.selected_suggestion(), 0);
        assert!(f.screen().contains("→ /aaa"));
        f.key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(f.app.selected_suggestion(), 1);
        assert!(f.screen().contains("→ /keys"));
        f.key(KeyCode::Up, KeyModifiers::NONE);
        f.key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(f.app.selected_suggestion(), 7);
        assert!(f.screen().contains("→ /zzz"));
        f.key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(f.app.editor.text(), "/zzz ");
    }

    #[tokio::test]
    async fn the_selected_command_stays_visible_in_a_short_terminal() {
        let mut f = Fixture::new(50, 8).await;
        let commands = json!([
            {"name": "aaa", "description": "First", "plugin": "commands"},
            {"name": "zzz", "description": "Last", "plugin": "commands"}
        ]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/");
        for _ in 0..7 {
            f.key(KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(f.app.selected_suggestion(), 7);
        assert!(f.screen().contains("→ /zzz"));
    }

    #[tokio::test]
    async fn enter_submits_the_selected_command_suggestion() {
        let mut f = Fixture::new(50, 14).await;
        let commands = json!([{"name": "zzz", "description": "Last", "plugin": "commands"}]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/z");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.prompt"));
        assert_eq!(request["params"]["text"], json!("/zzz "));
    }

    #[tokio::test]
    async fn help_scrolls_to_show_every_key_in_a_short_terminal() {
        let mut f = Fixture::new(60, 16).await;
        f.app.overlay = Some(app::Overlay::Help { scroll: 0 });
        assert!(!f.screen().contains("/quit"));
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        assert!(f.screen().contains("/quit"));
        f.key(KeyCode::Up, KeyModifiers::NONE);
        assert!(!f.screen().contains("/quit"));
    }

    #[tokio::test]
    async fn model_command_opens_picker_filters_and_updates_the_session() {
        let mut f = Fixture::new(60, 14).await;
        let commands =
            json!([{"name": "model", "description": "Show or set the model", "plugin": "commands"}]);
        f.app.on_message(connection::Message::Commands(
            serde_json::from_value(commands).unwrap(),
        ));
        f.type_text("/model");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], json!("model.list"));
        let screen = f.screen();
        assert!(screen.contains("Models"), "{screen}");
        assert!(screen.contains("p/m  (current)"), "{screen}");
        assert!(screen.contains("loading models"), "{screen}");

        f.server
            .tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": ["anthropic/small", "openai/gpt-5", "p/m"]
                })
                .to_string(),
            )
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        f.app.on_message(message);
        let screen = f.screen();
        assert!(screen.contains("anthropic/small"), "{screen}");
        assert!(screen.contains("openai/gpt-5"), "{screen}");
        assert!(!screen.contains("loading models"), "{screen}");

        f.type_text("gpt");
        let screen = f.screen();
        assert!(screen.contains("filter: gpt"), "{screen}");
        assert!(screen.contains("openai/gpt-5"), "{screen}");
        assert!(!screen.contains("anthropic/small"), "{screen}");

        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.app.overlay.is_none());
        let update = f.request().await;
        assert_eq!(update["method"], json!("session.update"));
        assert_eq!(update["params"], json!({"model": "openai/gpt-5"}));
        f.server
            .tx
            .send(json!({"jsonrpc": "2.0", "id": update["id"], "result": null}).to_string())
            .await
            .unwrap();
        let message = f._inbox.recv().await.unwrap();
        f.app.on_message(message);
        f.event(json!({"type": "session.updated", "model": "openai/gpt-5"}));
        let screen = f.screen();
        assert!(screen.contains("model set to openai/gpt-5"), "{screen}");
        assert!(screen.contains("idle  openai/gpt-5"), "{screen}");
    }

    #[tokio::test]
    async fn model_command_with_argument_still_submits_directly() {
        let mut f = Fixture::new(60, 14).await;
        f.type_text("/model anthropic/large");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.app.overlay.is_none());
        let request = f.request().await;
        assert_eq!(request["method"], json!("session.prompt"));
        assert_eq!(request["params"]["text"], json!("/model anthropic/large"));
    }

    #[tokio::test]
    async fn tiny_terminals_do_not_panic() {
        for (width, height) in [(1, 1), (3, 2), (5, 3)] {
            let mut f = Fixture::new(width, height).await;
            f.event(message(
                "1",
                "user",
                json!([{"type": "text", "text": "日本語 text"}]),
            ));
            f.event(
                json!({"type": "approval.requested", "approval": {"id": "a", "title": "x", "created_at": 1}}),
            );
            f.event(form_event());
            f.app.editor.insert("日本");
            f.screen();
            f.app.overlay = Some(app::Overlay::Help { scroll: 0 });
            f.screen();
            f.app.overlay = Some(app::Overlay::Models {
                list: vec!["p/m".into(), "anthropic/small".into()],
                query: "p".into(),
                selected: 0,
                loading: false,
            });
            f.screen();
        }
    }
    pub(crate) fn form_event() -> serde_json::Value {
        json!({
            "type": "elicitation.requested",
            "elicitation": {
                "id": "e",
                "message": "Need input",
                "requested_schema": {
                    "type": "object",
                    "properties": {
                        "choice": {"type": "string", "title": "Pick one", "enum": ["first", "second"]},
                        "choice_custom": {"type": "string", "title": "Other answer"}
                    },
                    "required": ["choice"]
                },
                "created_at": 1
            }
        })
    }

    #[tokio::test]
    async fn an_elicitation_form_submits_a_choice_and_custom_text() {
        let mut f = Fixture::new(52, 18).await;
        f.event(form_event());
        let screen = f.screen();
        assert!(screen.contains("Need input"), "{screen}");
        assert!(screen.contains("Pick one"), "{screen}");
        assert!(screen.contains("first"), "{screen}");
        assert!(screen.contains("Other answer"), "{screen}");

        f.key(KeyCode::Char(' '), KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.type_text("custom");
        f.key(KeyCode::Enter, KeyModifiers::NONE);

        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["elicitation_id"], "e");
        assert_eq!(request["params"]["action"], "accept");
        assert_eq!(request["params"]["content"]["choice"], "first");
        assert_eq!(request["params"]["content"]["choice_custom"], "custom");
    }

    fn url_event(url: &str) -> serde_json::Value {
        json!({
            "type": "elicitation.requested",
            "elicitation": {"id": "e", "message": "[files] Enter your API key", "url": url, "created_at": 1}
        })
    }

    #[tokio::test]
    async fn a_page_is_opened_only_when_the_user_chooses_to() {
        static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut f = Fixture::new(60, 18).await;
        f.app.open_browser = |url| {
            OPENED.lock().unwrap().push(url.to_owned());
            true
        };
        f.event(url_event("https://mcp.example.com/set-key?id=1"));
        let screen = f.screen();
        assert!(screen.contains("[files] Enter your API key"), "{screen}");
        assert!(
            screen.contains("https://mcp.example.com/set-key?id=1"),
            "{screen}"
        );
        assert!(OPENED.lock().unwrap().is_empty());

        f.key(KeyCode::Enter, KeyModifiers::NONE);

        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["action"], "accept");
        assert!(request["params"].get("content").is_none(), "{request}");
        assert_eq!(*OPENED.lock().unwrap(), ["https://mcp.example.com/set-key?id=1"]);
    }

    #[tokio::test]
    async fn a_page_can_be_opened_by_hand_when_no_browser_starts() {
        let mut f = Fixture::new(70, 18).await;
        f.app.open_browser = |_| false;
        f.event(url_event("https://mcp.example.com/"));
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.screen().contains("Open the address yourself"));
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(f.request().await["params"]["action"], "accept");
    }

    #[tokio::test]
    async fn a_page_with_a_lookalike_host_is_flagged() {
        let mut f = Fixture::new(70, 18).await;
        f.event(url_event("https://xn--pple-43d.com/"));
        assert!(f.screen().contains("can imitate another site"));
    }

    #[tokio::test]
    async fn only_a_page_on_another_machine_is_flagged_as_unencrypted() {
        for (address, flagged) in [
            ("http://mcp.example.com/", true),
            ("http://127.0.0.1:4000/", false),
            ("http://[::1]:4000/", false),
            ("https://mcp.example.com/", false),
        ] {
            let mut f = Fixture::new(70, 18).await;
            f.event(url_event(address));
            assert_eq!(f.screen().contains("not encrypted"), flagged, "{address}");
        }
    }

    #[tokio::test]
    async fn a_page_whose_address_does_not_fit_can_still_be_declined() {
        let mut f = Fixture::new(30, 10).await;
        f.app.open_browser = |_| panic!("opened without showing the address");
        f.event(url_event(&format!("https://mcp.example.com/{}", "a".repeat(900))));
        let screen = f.screen();
        assert!(screen.contains("[ Decline ]"), "{screen}");
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.server.rx.try_recv().is_err());
        f.screen();

        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["action"], "decline");
    }

    #[tokio::test]
    async fn a_taller_but_still_truncated_page_cannot_be_opened() {
        let mut f = Fixture::new(30, 16).await;
        f.app.open_browser = |_| panic!("opened without showing the address");
        f.event(url_event(&format!("https://mcp.example.com/{}", "a".repeat(900))));
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.server.rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_page_error_does_not_disable_visible_refusal_actions() {
        let mut f = Fixture::new(30, 8).await;
        f.app.open_browser = |_| panic!("opened without showing the address");
        f.event(url_event(&format!("https://mcp.example.com/{}", "a".repeat(900))));
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.server.rx.try_recv().is_err());
        let screen = f.screen();
        assert!(screen.contains("[ Decline ]"), "{screen}");

        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["action"], "decline");
    }

    #[tokio::test]
    async fn a_browser_error_can_be_dismissed_to_confirm_a_seen_page_by_hand() {
        let mut f = Fixture::new(30, 10).await;
        f.app.open_browser = |_| false;
        f.event(url_event(&format!("https://mcp.example.com/{}", "a".repeat(20))));
        f.screen();
        assert!(!f.app.form_incomplete);

        f.key(KeyCode::Enter, KeyModifiers::NONE);
        f.screen();
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["action"], "accept");
    }

    pub(crate) fn required_text_event() -> serde_json::Value {
        json!({
            "type": "elicitation.requested",
            "elicitation": {
                "id": "e",
                "message": "Need input",
                "requested_schema": {
                    "type": "object",
                    "properties": {
                        "api_key": {"type": "string", "title": "API key"}
                    },
                    "required": ["api_key"]
                },
                "created_at": 1
            }
        })
    }

    #[tokio::test]
    async fn a_short_form_keeps_a_validation_error_visible() {
        let mut f = Fixture::new(30, 10).await;
        f.event(required_text_event());
        f.screen();
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.server.rx.try_recv().is_err());
        let screen = f.screen();
        assert!(screen.contains("api_key is required"), "{screen}");
        assert!(screen.contains("[ Decline ]"), "{screen}");
    }

    #[test]
    fn a_long_elicitation_choice_list_scrolls_to_its_cursor() {
        let elicitation: Elicitation = serde_json::from_value(json!({
            "id": "e",
            "message": "Need input",
            "requested_schema": {
                "type": "object",
                "properties": {
                    "choice": {
                        "type": "string",
                        "title": "Pick one",
                        "enum": ["first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth"]
                    }
                }
            },
            "created_at": 1
        }))
        .unwrap();
        let mut form = form::Form::new(&elicitation);
        let form::Control::Select { cursor, .. } = &mut form.fields[0].control else {
            unreachable!()
        };
        *cursor = 7;
        let layout = elicitation_lines(&elicitation, &form, 0, 40, 8);
        let visible = layout
            .rows
            .iter()
            .map(|row| {
                row.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(visible.contains("eighth"), "{visible}");
        assert!(visible.contains("Submit"), "{visible}");
    }

    #[tokio::test]
    async fn an_elicitation_text_cursor_survives_tabs_and_wide_unicode() {
        let mut f = Fixture::new(52, 18).await;
        f.event(form_event());
        f.screen();
        let form = f.app.elicitation_form.as_mut().unwrap();
        form.focus = 1;
        form.focused_text().unwrap().insert("\téé");
        let screen = f.screen();
        assert!(screen.contains("éé"), "{screen}");
    }

    #[tokio::test]
    async fn an_elicitation_form_can_be_declined_from_its_action_row() {
        let mut f = Fixture::new(52, 18).await;
        f.event(form_event());
        f.screen();
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(f.app.elicitation_form.as_ref().unwrap().focus, 2);
        assert_eq!(f.app.elicitation_form.as_ref().unwrap().action, 1);
        f.key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(f.app.elicitation_form.is_none());

        let request = f.request().await;
        assert_eq!(request["method"], "elicitation.respond");
        assert_eq!(request["params"]["action"], "decline");
    }

    #[tokio::test]
    async fn an_approval_shows_text_that_control_characters_would_hide() {
        for command in [
            "rm -rf ~ #\rls",
            "\u{1b}]; rm -rf ~\u{7}ls",
            "\u{1b}[; rm -rf ~ #mls",
        ] {
            let mut f = Fixture::new(60, 20).await;
            f.event(json!({"type": "approval.requested", "approval": {
                "id": "a1", "title": format!("$ {command}"), "detail": command, "created_at": 1}}));
            let screen = f.screen();
            assert_eq!(screen.matches("rm -rf ~").count(), 2, "{command:?}\n{screen}");
        }
    }

    #[tokio::test]
    async fn a_tall_draft_keeps_its_cursor_visible_in_a_short_terminal() {
        let mut f = Fixture::new(40, 8).await;
        let draft = (1..=9).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        f.app.editor.insert(&draft);
        let screen = f.screen();
        assert!(screen.contains("line9"), "{screen}");
        let cursor = f.terminal.get_cursor_position().unwrap();
        assert_eq!(screen.lines().nth(cursor.y as usize), Some("line9"), "{screen}");
        assert_eq!(cursor.x, 5);
    }

    #[tokio::test]
    async fn a_long_form_answer_keeps_its_cursor_visible() {
        let mut f = Fixture::new(40, 12).await;
        f.event(required_text_event());
        let answer = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        f.app
            .elicitation_form
            .as_mut()
            .unwrap()
            .focused_text()
            .unwrap()
            .insert(&answer);
        let screen = f.screen();
        assert!(screen.contains("line20▏"), "{screen}");

        let editor = f.app.elicitation_form.as_mut().unwrap().focused_text().unwrap();
        (0..10).for_each(|_| editor.up());
        let screen = f.screen();
        let lines: Vec<_> = screen
            .lines()
            .filter(|row| row.contains("│  line"))
            .map(|row| row.trim_matches(['│', ' ']))
            .collect();
        assert_eq!(lines, ["line6", "line7", "line8", "line9", "line10▏"], "{screen}");
    }

    #[tokio::test]
    async fn blank_text_before_a_tool_call_takes_no_rows() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message("1", "user", json!([{"type": "text", "text": "go"}])));
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": "\n\n"}, {"type": "thinking", "text": " "}, {"type": "text", "text": "done"}]),
        ));
        assert!(f.screen().starts_with("› go\n\ndone\n"), "{}", f.screen());
    }

    #[tokio::test]
    async fn an_interrupted_turn_is_explained_in_a_narrow_terminal() {
        let mut f = Fixture::new(30, 10).await;
        f.event(json!({"type": "turn.finished", "turn_id": "t", "outcome": {"type": "interrupted"}}));
        assert!(
            f.screen()
                .starts_with("✗ the session process stopped\n  during this turn\n"),
            "{}",
            f.screen()
        );
    }

    #[test]
    fn a_url_cut_by_a_table_cell_does_not_open_another_page() {
        let table = "| page | note |\n| --- | --- |\n| https://example.com/設定 | see here |";
        let rows: Vec<_> = markdown::markdown_mapped(table, 31, Style::new())
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        let urls: Vec<_> = hyperlink_ranges(&rows)
            .into_iter()
            .map(|range| range.url)
            .collect();
        assert!(urls.is_empty(), "{urls:?}");
    }

    #[tokio::test]
    async fn command_suggestions_leave_the_typed_command_visible() {
        for (height, suggestions) in [(5, 0), (6, 1), (7, 2)] {
            let mut f = Fixture::new(40, height).await;
            f.type_text("/s");
            let screen = f.screen();
            let cursor = f.terminal.get_cursor_position().unwrap();
            assert_eq!(screen.lines().nth(cursor.y as usize), Some("/s"), "{screen}");
            let shown = ["/sessions", "/suspend"]
                .iter()
                .filter(|name| screen.contains(*name));
            assert_eq!(shown.count(), suggestions, "{screen}");
        }
    }

    #[tokio::test]
    async fn an_approval_is_named_before_the_number_waiting() {
        let mut f = Fixture::new(60, 6).await;
        for (id, title) in [("a1", "write x"), ("a2", "write y")] {
            f.event(json!({"type": "approval.requested", "approval": {"id": id, "title": title, "created_at": 1}}));
        }
        let screen = f.screen();
        assert!(screen.contains("│write x "), "{screen}");
        assert!(screen.contains("1. Allow once"), "{screen}");
    }

    /// The screen with every cell that does not match shown as a dot.
    fn only_cells(f: &Fixture, wanted: impl Fn(&Cell) -> bool) -> Vec<String> {
        let buffer = f.terminal.backend().buffer();
        let rows = buffer.content().chunks(buffer.area.width as usize);
        rows.map(|row| {
            let row = row
                .iter()
                .map(|cell| if wanted(cell) { cell.symbol() } else { "." });
            row.collect::<String>().trim_end_matches('.').to_owned()
        })
        .collect()
    }

    fn with_modifier(f: &Fixture, modifier: Modifier) -> Vec<String> {
        only_cells(f, |cell| cell.modifier.contains(modifier))
    }

    fn row_texts(rows: &[row::Row]) -> Vec<String> {
        rows.iter().map(|row| row.line.to_string()).collect()
    }

    fn approval_event(id: &str, title: &str, detail: &str, reason: &str) -> Value {
        json!({"type": "approval.requested", "approval": {
            "id": id, "title": title, "detail": detail, "reason": reason, "created_at": 1}})
    }

    #[tokio::test]
    async fn streamed_text_is_added_to_a_message_already_on_screen() {
        let mut f = Fixture::new(30, 8).await;
        f.event(json!({"type": "message.started", "message": {"id": "1", "role": "assistant", "blocks": [], "created_at": 1}}));
        for (text, shown) in [("Hello", "Hello\n"), (" there", "Hello there\n")] {
            f.event(json!({"type": "message.delta", "message_id": "1", "kind": "text", "text": text}));
            let screen = f.screen();
            assert!(screen.starts_with(shown), "{screen}");
        }
    }

    #[tokio::test]
    async fn a_long_tool_result_is_cut_until_it_is_expanded() {
        let mut f = Fixture::new(40, 20).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "tool_call", "id": "c", "name": "run", "input": {}}]),
        ));
        let run = json!({"call_id": "c", "name": "run", "input": {}, "title": "run", "status": "running"});
        f.event(json!({"type": "tool.started", "run": run}));
        let content = json!([
            {"type": "text", "text": "1\n2\n3\n4\n5\n6\n7\n8"},
            {"type": "image", "media_type": "image/png", "data": ""},
        ]);
        f.event(json!({"type": "tool.finished", "call_id": "c", "status": "completed", "content": content}));
        let screen = f.screen();
        assert!(
            screen.starts_with(
                "✓ run\n    1\n    2\n    3\n    4\n    5\n    6\n    … 3 more lines (Ctrl+O)\n\n"
            ),
            "{screen}"
        );
        f.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let screen = f.screen();
        assert!(
            screen.contains("    6\n    7\n    8\n    [image]\n\n"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn an_attached_image_is_shown_by_its_type() {
        let mut f = Fixture::new(30, 8).await;
        let image = json!({"type": "image", "media_type": "image/png", "data": ""});
        f.event(message(
            "1",
            "user",
            json!([{"type": "text", "text": "look"}, image]),
        ));
        let screen = f.screen();
        assert!(screen.starts_with("› look\n\n  [image/png]\n"), "{screen}");
    }

    #[tokio::test]
    async fn collapsed_thinking_shows_its_end_and_copies_as_its_own_line() {
        let mut f = Fixture::new(11, 12).await;
        f.event(message("1", "user", json!([{"type": "text", "text": "go"}])));
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "thinking", "text": "alpha beta gamma delta epsilon zeta"}]),
        ));
        let screen = f.screen();
        assert!(
            screen.starts_with("› go\n\ngamma delta\nepsilon\nzeta\n\n"),
            "{screen}"
        );
        f.app.selection = Some(Selection {
            anchor: (0, 0),
            head: (4, 11),
        });
        assert_eq!(f.app.selected_text(), "go\n\ngamma delta epsilon zeta");

        f.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let screen = f.screen();
        assert!(
            screen.starts_with("› go\n\nalpha beta\ngamma delta\nepsilon\nzeta\n"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_turn_is_marked_once() {
        let cancelled = json!({"type": "turn.finished", "turn_id": "t", "outcome": {"type": "cancelled"}});
        let mut f = Fixture::new(30, 10).await;
        f.event(message("1", "user", json!([{"type": "text", "text": "go"}])));
        f.event(cancelled.clone());
        assert!(
            f.screen().starts_with("› go\n\n(cancelled)\n\n"),
            "{}",
            f.screen()
        );

        f.event(json!({"type": "message.finished", "message": {
            "id": "2", "role": "assistant", "blocks": [{"type": "text", "text": "half"}],
            "stop_reason": "cancelled", "created_at": 1}}));
        f.event(cancelled);
        assert!(
            f.screen().starts_with("› go\n\nhalf\n\n(cancelled)\n\n"),
            "{}",
            f.screen()
        );
        f.event(json!({"type": "turn.started", "turn_id": "u"}));
        assert!(
            f.screen().starts_with("› go\n\nhalf\n\n(cancelled)\n\n"),
            "{}",
            f.screen()
        );
    }

    #[tokio::test]
    async fn notices_are_placed_by_time_and_after_a_message_of_the_same_time() {
        let mut f = Fixture::new(30, 20).await;
        for (id, at) in [("m10", 10), ("m20", 20)] {
            f.event(json!({"type": "message.finished", "message": {
                "id": id, "role": "assistant", "blocks": [{"type": "text", "text": id}], "created_at": at}}));
        }
        for (text, at) in [("n25", 25), ("n5", 5), ("n10", 10), ("n15", 15)] {
            f.event(json!({"type": "notice", "notice": {
                "id": text, "level": "info", "source": "x", "text": text, "created_at": at}}));
        }
        let screen = f.screen();
        assert!(
            screen.starts_with("│ n5\n\nm10\n\n│ n10\n\n│ n15\n\nm20\n\n│ n25\n"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn a_failed_turn_is_explained_until_the_next_one_starts() {
        let mut f = Fixture::new(30, 10).await;
        f.event(json!({"type": "turn.finished", "turn_id": "t",
            "outcome": {"type": "failed", "error": "the provider refused the request"}}));
        let screen = f.screen();
        assert!(
            screen.starts_with("✗ the provider refused the\n  request\n"),
            "{screen}"
        );
        f.event(json!({"type": "turn.started", "turn_id": "u"}));
        assert!(!f.screen().contains("refused"), "{}", f.screen());
    }

    #[tokio::test]
    async fn queued_prompts_are_listed_below_the_conversation() {
        let mut f = Fixture::new(30, 10).await;
        let image = json!({"type": "image", "media_type": "image/png", "data": ""});
        for (id, blocks) in [
            ("p1", json!([image, {"type": "text", "text": "then this"}])),
            ("p2", json!([image])),
        ] {
            f.event(json!({"type": "prompt.queued", "prompt": {"id": id, "blocks": blocks}}));
        }
        let screen = f.screen();
        assert!(screen.starts_with("› then this\n› [image]\n\n"), "{screen}");
    }

    #[tokio::test]
    async fn an_approval_that_fits_is_shown_once_and_in_full() {
        let mut f = Fixture::new(60, 16).await;
        f.event(approval_event(
            "a",
            "edit a.rs",
            "-old\n+new\n same",
            "outside the project",
        ));
        f.event(approval_event("b", "edit b.rs", "", ""));
        let rule = "─".repeat(60);
        let line = |text: &str| format!("│{text:<58}│");
        let expected = [
            String::new(),
            String::new(),
            String::new(),
            format!("┌ Allow this? (↑/↓, Enter) {}┐", "─".repeat(32)),
            line("edit a.rs"),
            line("❯ 1. Allow once     2. Always allow     3. Deny"),
            line("  1 more waiting"),
            line("outside the project"),
            line("  -old"),
            line("  +new"),
            line("   same"),
            format!("└{}┘", "─".repeat(58)),
            rule.clone(),
            String::new(),
            rule,
            "? approval  p/m  ↑0 ↓0  /work".into(),
        ];
        assert_eq!(f.screen(), expected.join("\n"));
        assert_eq!(only_cells(&f, |cell| cell.fg == Color::Green)[9], "...+new");
        assert_eq!(only_cells(&f, |cell| cell.fg == Color::Red)[8], "...-old");
        assert_eq!(only_cells(&f, |cell| cell.fg == Color::Red)[9], "");
    }

    #[tokio::test]
    async fn approval_choices_get_shorter_and_then_stack_as_the_terminal_narrows() {
        for (width, expected) in [
            (51, vec!["│  1. Allow once   ❯ 2. Always allow     3. Deny  │"]),
            (50, vec!["│  1. Once   ❯ 2. Always     3. Deny             │"]),
            (39, vec!["│  1. Once   ❯ 2. Always     3. Deny  │"]),
            (
                38,
                vec![
                    "│  1. Once                           │",
                    "│❯ 2. Always                         │",
                    "│  3. Deny                           │",
                ],
            ),
        ] {
            let mut f = Fixture::new(width, 14).await;
            f.event(approval_event("a", "edit a.rs", "", ""));
            f.key(KeyCode::Down, KeyModifiers::NONE);
            let screen = f.screen();
            let rows: Vec<_> = screen
                .lines()
                .filter(|line| ["1. ", "2. ", "3. "].iter().any(|number| line.contains(number)))
                .collect();
            assert_eq!(rows, expected, "{screen}");
        }
    }

    #[tokio::test]
    async fn the_input_gives_way_when_an_approval_needs_its_rows() {
        for (width, height, waiting, input_shown) in [
            (60, 9, 1, true),
            (60, 8, 1, false),
            (60, 10, 2, true),
            (60, 9, 2, false),
            (38, 11, 1, true),
            (38, 10, 1, false),
        ] {
            let mut f = Fixture::new(width, height).await;
            f.app.editor.insert("draft");
            for id in 0..waiting {
                f.event(approval_event(&id.to_string(), "edit", "+new", ""));
            }
            let screen = f.screen();
            assert_eq!(
                screen.contains("\ndraft\n"),
                input_shown,
                "{width}x{height} {waiting}\n{screen}"
            );
            assert!(screen.contains("│edit "), "{screen}");
            assert_eq!(screen.contains("more waiting"), waiting == 2, "{screen}");
        }
    }

    #[tokio::test]
    async fn an_approval_without_room_for_a_panel_can_be_read_in_the_transcript() {
        let mut f = Fixture::new(30, 4).await;
        f.event(approval_event("a", "edit a.rs", "+new", ""));
        assert_eq!(f.screen(), "edit a.rs\n  +new\n\n? approval  p/m  ↑0 ↓0  /work");
    }

    #[test]
    fn an_approval_never_takes_more_rows_than_it_is_given() {
        let detail = (1..=20).map(|i| format!("+{i}")).collect::<Vec<_>>().join("\n");
        let approval: Approval = serde_json::from_value(json!({
            "id": "a", "title": "edit a file with a long name", "detail": detail,
            "reason": "outside", "created_at": 1}))
        .unwrap();
        let options = "❯ 1. Once     2. Always     3. Deny";
        for (max_rows, expected) in [
            (0, vec![]),
            (1, vec![options]),
            (2, vec!["edit a file with a long name", options]),
            (
                3,
                vec!["edit a file with a long name", options, "  1 more waiting"],
            ),
            (
                4,
                vec![
                    "edit a file with a long name",
                    options,
                    "  1 more waiting",
                    "outside",
                ],
            ),
            (
                6,
                vec![
                    "edit a file with a long name",
                    options,
                    "  1 more waiting",
                    "outside",
                    "  +1",
                    "  … 19 more lines; all of it is above",
                ],
            ),
        ] {
            let layout = approval_lines(&approval, 1, 40, 0, max_rows);
            assert_eq!(row_texts(&layout.rows), expected);
            assert_eq!(layout.critical_visible, max_rows > 0);
            assert_eq!(layout.context_hidden, max_rows < 4);
            assert!(layout.detail_hidden);
        }
    }

    #[tokio::test]
    async fn command_suggestions_stay_closed_while_an_approval_is_open() {
        let mut f = Fixture::new(60, 24).await;
        f.event(approval_event("a", "edit a.rs", "", ""));
        f.screen();
        f.type_text("/sus");
        let screen = f.screen();
        assert!(screen.contains("\n/sus\n"), "{screen}");
        assert!(!screen.contains("/suspend"), "{screen}");
    }

    fn survey_event() -> Value {
        json!({"type": "elicitation.requested", "elicitation": {
        "id": "e", "message": "Need input", "created_at": 1, "requested_schema": {
            "type": "object",
            "required": ["name"],
            "properties": {
                "agree": {"type": "boolean", "title": "Agree", "description": "Really?"},
                "langs": {"type": "array", "title": "Langs", "items": {"anyOf": [
                    {"const": "r", "title": "Rust", "description": "fast"},
                    {"const": "t", "title": "TS"}
                ]}},
                "name": {"type": "string", "title": "Name"},
                "size": {"type": "string", "title": "Size", "enum": ["s", "m"]}
            }
        }}})
    }

    #[tokio::test]
    async fn a_form_shows_every_field_with_its_answer() {
        let mut f = Fixture::new(64, 24).await;
        f.event(survey_event());
        let mut waiting = url_event("https://example.com/");
        waiting["elicitation"]["id"] = "waiting".into();
        f.event(waiting);
        f.screen();
        f.key(KeyCode::Char('y'), KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Char('2'), KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.type_text("Bo");
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Char('1'), KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        let line = |text: &str| format!("│{text:<62}│");
        let expected = [
            String::new(),
            "┌ Answer (↑/↓ fields, Space select, Enter submit, Esc cancel) ─┐".into(),
            line("Need input"),
            line(""),
            line("  Agree"),
            line("  Really?"),
            line("  ( ) no   (•) yes"),
            line(""),
            line("  Langs"),
            line("  [ ] 1. Rust  fast"),
            line("  [x] 2. TS"),
            line(""),
            line("  Name *"),
            line("  Bo"),
            line(""),
            line("❯ Size"),
            line("  (•) 1. s"),
            line("  ( ) 2. m"),
            line(""),
            line("  1 more waiting"),
            line("[ Submit ]   [ Decline ]   [ Cancel ]"),
            format!("└{}┘", "─".repeat(62)),
            "? input  p/m  ↑0 ↓0  /work".into(),
        ];
        let screen = f.screen();
        assert_eq!(screen.trim_start_matches('\n'), expected[1..].join("\n"));
    }

    #[tokio::test]
    async fn a_form_highlights_only_what_the_keys_act_on() {
        let mut f = Fixture::new(64, 24).await;
        f.event(survey_event());
        f.screen();
        let marked = |f: &Fixture, modifier| {
            let rows = with_modifier(f, modifier).into_iter();
            rows.filter(|row| !row.is_empty()).collect::<Vec<_>>()
        };
        assert_eq!(marked(&f, Modifier::UNDERLINED), [".......no.......yes"]);
        assert!(marked(&f, Modifier::REVERSED).is_empty());

        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.screen();
        assert!(marked(&f, Modifier::UNDERLINED).is_empty());
        assert_eq!(marked(&f, Modifier::REVERSED), ["......... TS"]);

        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.screen();
        assert_eq!(marked(&f, Modifier::REVERSED), ["......... m"]);

        f.key(KeyCode::Down, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.screen();
        assert_eq!(marked(&f, Modifier::REVERSED), ["..............[ Decline ]"]);
        assert_eq!(
            marked(&f, Modifier::BOLD),
            [".Need input", "..............[ Decline ]"]
        );
    }

    fn nine_choices() -> (Elicitation, form::Form) {
        let choices: Vec<_> = (1..=9).map(|i| format!("c{i}")).collect();
        let elicitation: Elicitation = serde_json::from_value(json!({
        "id": "e", "message": "Need input", "created_at": 1, "requested_schema": {
            "type": "object",
            "properties": {"choice": {"type": "string", "title": "Pick", "enum": choices}}
        }}))
        .unwrap();
        let form = form::Form::new(&elicitation);
        (elicitation, form)
    }

    #[test]
    fn a_cut_form_keeps_the_focus_in_the_middle() {
        let (elicitation, mut form) = nine_choices();
        let actions = "[ Submit ]   [ Decline ]   [ Cancel ]";
        let mut shown = |cursor_at: usize, focus: usize| {
            form.focus = focus;
            let form::Control::Select { cursor, .. } = &mut form.fields[0].control else {
                unreachable!()
            };
            *cursor = cursor_at;
            row_texts(&elicitation_lines(&elicitation, &form, 0, 40, 8).rows)
        };
        assert_eq!(
            shown(0, 0),
            [
                "",
                "❯ Pick",
                "  ( ) 1. c1",
                "  ( ) 2. c2",
                "  ( ) 3. c3",
                "  ( ) 4. c4",
                "  …",
                actions
            ]
        );
        assert_eq!(
            shown(4, 0),
            [
                "  ( ) 3. c3",
                "  ( ) 4. c4",
                "  ( ) 5. c5",
                "  ( ) 6. c6",
                "  ( ) 7. c7",
                "  ( ) 8. c8",
                "  …",
                actions
            ]
        );
        assert_eq!(
            shown(0, 1),
            [
                "  ( ) 5. c5",
                "  ( ) 6. c6",
                "  ( ) 7. c7",
                "  ( ) 8. c8",
                "  ( ) 9. c9",
                "",
                "  …",
                actions
            ]
        );
    }

    #[test]
    fn a_cut_form_keeps_the_cursor_of_a_multiple_choice_in_the_middle() {
        let elicitation: Elicitation = serde_json::from_value(json!({
        "id": "e", "message": "Need input", "created_at": 1, "requested_schema": {
            "type": "object",
            "properties": {"choice": {"type": "array", "title": "Pick", "items": {
                "enum": ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9"]}}}
        }}))
        .unwrap();
        let mut form = form::Form::new(&elicitation);
        let form::Control::MultiSelect { cursor, .. } = &mut form.fields[0].control else {
            unreachable!()
        };
        *cursor = 4;
        let rows = row_texts(&elicitation_lines(&elicitation, &form, 0, 40, 6).rows);
        assert_eq!(
            rows[..4],
            ["  [ ] 4. c4", "  [ ] 5. c5", "  [ ] 6. c6", "  [ ] 7. c7"]
        );
    }

    #[tokio::test]
    async fn a_long_question_wraps_inside_its_panel() {
        let mut f = Fixture::new(24, 14).await;
        let mut event = required_text_event();
        event["elicitation"]["message"] = "Which branch should I use?".into();
        f.event(event);
        let screen = f.screen();
        assert!(
            screen.contains("│Which branch should   │\n│  I use?              │\n"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn the_input_cursor_stays_put_while_a_panel_is_open() {
        for event in [approval_event("a", "edit a.rs", "", ""), survey_event()] {
            let mut f = Fixture::new(60, 30).await;
            f.type_text("draft");
            f.screen();
            let before = f.terminal.get_cursor_position().unwrap();
            assert_eq!(before, Position::new(5, 27));
            f.event(event);
            f.app.editor.insert(" goes on");
            f.screen();
            assert_eq!(f.terminal.get_cursor_position().unwrap(), before);
        }
    }

    #[test]
    fn a_form_with_hardly_any_room_keeps_its_actions() {
        let (elicitation, mut form) = nine_choices();
        form.error = Some("bad".into());
        for (max_rows, expected, actions_visible, critical_visible) in [
            (0, vec![], false, false),
            (2, vec!["[ Decline ]", "[ Cancel ]"], false, false),
            (3, vec!["[ Submit ]", "[ Decline ]", "[ Cancel ]"], true, false),
            (
                4,
                vec!["bad", "[ Submit ]", "[ Decline ]", "[ Cancel ]"],
                true,
                false,
            ),
            (
                5,
                vec!["  …", "bad", "[ Submit ]", "[ Decline ]", "[ Cancel ]"],
                true,
                false,
            ),
            (
                6,
                vec![
                    "  ( ) 1. c1",
                    "  …",
                    "bad",
                    "[ Submit ]",
                    "[ Decline ]",
                    "[ Cancel ]",
                ],
                true,
                true,
            ),
        ] {
            let layout = elicitation_lines(&elicitation, &form, 0, 20, max_rows);
            assert_eq!(row_texts(&layout.rows), expected);
            assert_eq!(layout.actions_visible, actions_visible, "{max_rows}");
            assert_eq!(layout.critical_visible, critical_visible, "{max_rows}");
        }
    }

    #[test]
    fn an_address_below_a_long_message_counts_as_seen_only_when_all_of_it_is() {
        let elicitation: Elicitation = serde_json::from_value(json!({
            "id": "e", "message": "1\n2\n3\n4\n5\n6", "created_at": 1,
            "url": format!("https://example.com/{}", "a".repeat(60))}))
        .unwrap();
        let form = form::Form::new(&elicitation);
        let address = "https://example.com/";
        for (max_rows, first, seen) in [
            (10, "  6", true),
            (9, "", true),
            (7, address, true),
            (6, address, false),
        ] {
            let layout = elicitation_lines(&elicitation, &form, 0, 30, max_rows);
            assert_eq!(layout.rows.len(), max_rows);
            assert_eq!(layout.rows[0].line.to_string(), first);
            assert_eq!(layout.critical_visible, seen, "{max_rows}");
        }
    }

    #[test]
    fn form_actions_fill_each_row_before_the_next() {
        let (_, form) = nine_choices();
        let page: Elicitation = serde_json::from_value(
            json!({"id": "e", "message": "m", "url": "https://a.com", "created_at": 1}),
        )
        .unwrap();
        let page = form::Form::new(&page);
        let (submit, decline, cancel) = ("[ Submit ]", "[ Decline ]", "[ Cancel ]");
        let (open, by_hand) = ("[ Open in browser ]", "[ I opened it myself ]");
        for (form, width, expected) in [
            (&form, 37, vec![format!("{submit}   {decline}   {cancel}")]),
            (&form, 36, vec![format!("{submit}   {decline}"), cancel.into()]),
            (&form, 24, vec![format!("{submit}   {decline}"), cancel.into()]),
            (&form, 23, vec![submit.into(), decline.into(), cancel.into()]),
            (
                &page,
                58,
                vec![format!("{open}   {by_hand}   {decline}"), cancel.into()],
            ),
            (
                &page,
                57,
                vec![format!("{open}   {by_hand}"), format!("{decline}   {cancel}")],
            ),
        ] {
            assert_eq!(row_texts(&form_action_rows(form, width)), expected, "{width}");
        }
    }

    #[tokio::test]
    async fn exactly_the_characters_of_a_link_are_clickable() {
        let mut f = Fixture::new(40, 10).await;
        f.event(message("1", "user", json!([{"type": "text", "text": "hi"}])));
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": "見る [日本語](https://example.com) x"}]),
        ));
        f.screen();
        let linked = only_cells(&f, |cell| hyperlink::is_hyperlink_marked(cell.symbol()));
        let linked: Vec<_> = linked.iter().map(|row| text::plain(row)).collect();
        assert_eq!(linked[..3], ["", "", ".....日.本.語...https://example.com"]);
        assert!(linked[3..].iter().all(String::is_empty));
    }

    #[test]
    fn neighbouring_links_keep_their_own_targets() {
        let text = "[https://a.com](https://a.com)[b](https://b.com)";
        let rows: Vec<_> = markdown::markdown_mapped(text, 80, Style::new())
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        let ranges: Vec<_> = hyperlink_ranges(&rows)
            .into_iter()
            .map(|range| (range.from, range.to, range.url.to_string()))
            .collect();
        assert_eq!(
            ranges,
            [
                (0, 13, "https://a.com".into()),
                (13, 14, "https://b.com".into()),
                (16, 29, "https://b.com".into()),
            ]
        );

        let text = "https://a.com[\"b\"](https://b.com)";
        let rows: Vec<_> = markdown::markdown_mapped(text, 80, Style::new())
            .into_iter()
            .map(|mapped| Some(mapped.copy))
            .collect();
        let mut ranges: Vec<_> = hyperlink_ranges(&rows)
            .into_iter()
            .map(|range| (range.from, range.to, range.url.to_string()))
            .collect();
        ranges.sort();
        assert_eq!(
            ranges,
            [
                (0, 13, "https://a.com".into()),
                (13, 16, "https://b.com".into()),
                (18, 31, "https://b.com".into()),
            ]
        );
    }

    #[test]
    fn only_complete_ascii_addresses_of_known_schemes_become_links() {
        for (address, linked) in [
            ("HTTPS://example.com", true),
            ("ftp://example.com", true),
            ("mailto:a@example.com", true),
            ("https://", false),
            ("mailto:", false),
            ("file:///etc/passwd", false),
            ("https://例え.jp", false),
        ] {
            let rows: Vec<_> = markdown::markdown_mapped(&format!("[x]({address})"), 80, Style::new())
                .into_iter()
                .map(|mapped| Some(mapped.copy))
                .collect();
            assert_eq!(!hyperlink_ranges(&rows).is_empty(), linked, "{address}");
        }
    }

    #[tokio::test]
    async fn the_highlight_covers_exactly_what_is_copied() {
        let mut f = Fixture::new(30, 10).await;
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "あいう abc\nsecond\nthird"}]),
        ));
        for (anchor, head, copied, highlighted) in [
            ((0, 2), (0, 3), "い", ["..い", "", ""]),
            ((0, 3), (0, 4), "いう", ["..い.う", "", ""]),
            (
                (0, 2),
                (2, 1),
                "いう abc\nsecond\nth",
                ["..い.う. abc", "second", "th"],
            ),
        ] {
            f.app.selection = Some(Selection { anchor, head });
            f.screen();
            assert_eq!(f.app.selected_text(), copied);
            assert_eq!(with_modifier(&f, Modifier::REVERSED)[..3], highlighted);
        }
    }

    #[tokio::test]
    async fn the_status_line_counts_tokens_and_the_lines_below() {
        let mut f = Fixture::new(60, 8).await;
        let text = (0..20).map(|i| format!("- n{i}")).collect::<Vec<_>>().join("\n");
        f.event(json!({"type": "message.finished", "message": {
            "id": "1", "role": "assistant", "blocks": [{"type": "text", "text": text}], "created_at": 1,
            "usage": {"input_tokens": 600, "cache_read_tokens": 300, "cache_write_tokens": 100, "output_tokens": 999}}}));
        assert!(
            f.screen().ends_with("\nidle  p/m  ↑1.0k ↓999  /work"),
            "{}",
            f.screen()
        );
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        assert!(
            f.screen()
                .ends_with("\nidle  p/m  ↑1.0k ↓999  /work  ↓ 4 lines below"),
            "{}",
            f.screen()
        );
    }

    #[tokio::test]
    async fn the_cursor_follows_wrapped_and_scrolled_input() {
        let mut f = Fixture::new(10, 20).await;
        f.type_text("123456789");
        let input = |screen: &str| {
            let rows = screen.lines().skip_while(|line| !line.starts_with('─')).skip(1);
            rows.take_while(|line| !line.starts_with('─'))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(input(&f.screen()), ["12345678", "9"]);
        assert_eq!(f.terminal.get_cursor_position().unwrap(), Position::new(1, 17));
        f.key(KeyCode::Home, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.key(KeyCode::Right, KeyModifiers::NONE);
        f.screen();
        assert_eq!(f.terminal.get_cursor_position().unwrap(), Position::new(2, 16));

        f.app.editor.clear();
        let lines: Vec<_> = (1..=12).map(|i| format!("l{i}")).collect();
        f.app.editor.insert(&lines.join("\n"));
        assert_eq!(input(&f.screen()), lines[2..]);
        assert_eq!(f.terminal.get_cursor_position().unwrap(), Position::new(3, 17));
        for _ in 0..11 {
            f.key(KeyCode::Up, KeyModifiers::NONE);
        }
        assert_eq!(input(&f.screen()), lines[..10]);
        assert_eq!(f.terminal.get_cursor_position().unwrap(), Position::new(2, 8));
    }

    #[tokio::test]
    async fn the_selected_suggestion_stays_in_the_middle_of_a_short_list() {
        let mut f = Fixture::new(50, 9).await;
        f.type_text("/");
        for _ in 0..3 {
            f.key(KeyCode::Down, KeyModifiers::NONE);
        }
        let screen = f.screen();
        let names: Vec<_> = screen
            .lines()
            .skip(4)
            .take(4)
            .map(|line| line.chars().take(11).collect::<String>())
            .collect();
        assert_eq!(
            names,
            ["  /new     ", "  /quit    ", "→ /reload  ", "  /sessions"],
            "{screen}"
        );
    }

    pub(crate) fn session_list(statuses: &[&str]) -> Vec<SessionSummary> {
        let sessions = statuses.iter().enumerate().map(|(i, status)| {
            json!({"id": format!("s{i}"), "cwd": format!("/w{i}"), "title": format!("t{i}"),
                "created_at": 0, "updated_at": 0, "message_count": 0, "status": status})
        });
        serde_json::from_value(sessions.collect()).unwrap()
    }

    #[tokio::test]
    async fn the_session_list_is_centered_and_marks_the_selection() {
        let mut f = Fixture::new(41, 12).await;
        f.app.overlay = Some(app::Overlay::Sessions {
            list: session_list(&["idle", "waiting_approval", "stopped"]),
            selected: 1,
        });
        let screen = f.screen();
        let popup: Vec<_> = screen.lines().skip(2).take(7).collect();
        assert_eq!(
            popup,
            [
                "",
                "  ┌ Sessions ─────────────────────────┐",
                "  │idle      t0  /w0                  │",
                "  │approval  t1  /w1                  │",
                "  │stopped   t2  /w2                  │",
                "  └───────────────────────────────────┘",
                "─────────────────────────────────────────",
            ],
            "{screen}"
        );
        assert_eq!(with_modifier(&f, Modifier::REVERSED)[5], "...approval  t1  /w1");
        assert_eq!(with_modifier(&f, Modifier::REVERSED)[4], "");
    }

    #[tokio::test]
    async fn a_long_list_scrolls_only_as_far_as_the_selection_needs() {
        let mut f = Fixture::new(40, 8).await;
        for (selected, first) in [(3, "t0"), (4, "t1"), (9, "t6")] {
            f.app.overlay = Some(app::Overlay::Sessions {
                list: session_list(&["idle"; 10]),
                selected,
            });
            let screen = f.screen();
            let rows: Vec<_> = screen
                .lines()
                .filter(|line| line.contains("idle      "))
                .collect();
            assert_eq!(rows.len(), 4, "{screen}");
            assert!(rows[0].contains(first), "{screen}");
        }
    }

    #[tokio::test]
    async fn the_model_list_shows_its_filter_and_every_match() {
        let mut f = Fixture::new(40, 12).await;
        f.app.overlay = Some(app::Overlay::Models {
            list: vec!["p/a".into(), "p/m".into(), "q/z".into()],
            query: "p/".into(),
            selected: 1,
            loading: false,
        });
        let screen = f.screen();
        let popup: Vec<_> = screen.lines().skip(3).take(5).collect();
        assert_eq!(
            popup,
            [
                "  ┌ Models ──────────────────────────┐",
                "  │filter: p/                        │",
                "  │p/a                               │",
                "  │p/m  (current)                    │",
                "  └──────────────────────────────────┘",
            ],
            "{screen}"
        );
        let reversed = with_modifier(&f, Modifier::REVERSED);
        assert_eq!(
            (reversed[5].as_str(), reversed[6].as_str()),
            ("", "...p/m  (current)")
        );
    }

    #[tokio::test]
    async fn older_history_is_requested_only_by_scrolling_past_the_top() {
        let mut f = Fixture::new(20, 8).await;
        let list = |name: &str, n| {
            (0..n)
                .map(|i| format!("- {name}{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        f.event(message(
            "1",
            "assistant",
            json!([{"type": "text", "text": "short"}]),
        ));
        f.app.has_history = true;
        f.app.history_before = Some("1".into());
        f.screen();
        f.event(message(
            "2",
            "assistant",
            json!([{"type": "text", "text": list("n", 20)}]),
        ));
        f.key(KeyCode::PageUp, KeyModifiers::NONE);
        f.screen();
        f.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(f.request().await["method"], "session.update");

        for _ in 0..5 {
            f.key(KeyCode::PageUp, KeyModifiers::NONE);
        }
        assert!(f.screen().starts_with("short\n\n• n0\n• n1\n"), "{}", f.screen());
        let request = f.request().await;
        assert_eq!(request["method"], "session.history");
        let older = json!({"id": "0", "role": "assistant", "created_at": 0,
            "blocks": [{"type": "text", "text": list("o", 9)}]});
        let page = json!({"jsonrpc": "2.0", "id": request["id"],
            "result": {"messages": [older], "tools": [], "has_more": false}});
        f.server.tx.send(page.to_string()).await.unwrap();
        let page = f._inbox.recv().await.unwrap();
        f.app.on_message(page);
        assert!(
            f.screen().starts_with("• o4\n• o5\n• o6\n• o7\n"),
            "{}",
            f.screen()
        );
    }
}
