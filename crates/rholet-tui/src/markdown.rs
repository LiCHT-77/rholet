use crate::text;
use comrak::{
    Arena, Node, Options,
    nodes::{ListDelimType, ListType, NodeList, NodeTable, NodeValue, TableAlignment},
    parse_document,
};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

/// Rendering recurses, so deeper nesting is shown as its source instead.
const MAX_DEPTH: usize = 32;
const MIN_COLUMN: usize = 6;
const DIM: Style = Style::new().fg(Color::DarkGray);
const CODE: Color = Color::Cyan;

type Spans = Vec<Span<'static>>;
type TableLine = (Spans, Vec<text::TextLink>);

pub fn markdown_mapped(text: &str, width: usize, base: Style) -> Vec<text::MappedLine> {
    let source = text::plain_with_tab_stops(text);
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.tasklist = true;
    // CommonMark alone does not close the emphasis in `**「重要」**です`.
    options.extension.cjk_friendly_emphasis = true;
    let arena = Arena::new();
    let root = parse_document(&arena, &source, &options);
    let mut renderer = Renderer {
        source: source.lines().collect(),
        width,
        base,
        prefix: String::new(),
        quoted: false,
        marker: None,
        lines: Vec::new(),
    };
    renderer.blocks(root, 0);
    renderer.lines
}

struct Marker {
    prefix: String,
    bullet: &'static str,
    /// Unlike the bullet, this is part of the copied text.
    label: String,
}

struct InlineLine {
    indent: String,
    spans: Spans,
    links: Vec<text::TextLink>,
}

struct Renderer<'s> {
    source: Vec<&'s str>,
    width: usize,
    base: Style,
    prefix: String,
    quoted: bool,
    marker: Option<Marker>,
    lines: Vec<text::MappedLine>,
}

impl Renderer<'_> {
    fn blocks(&mut self, parent: Node<'_>, depth: usize) {
        for (index, node) in parent.children().enumerate() {
            if index > 0 {
                self.keep_blank_line(node.data().sourcepos.start.line);
            }
            self.block(node, depth);
        }
    }

    fn block(&mut self, node: Node<'_>, depth: usize) {
        let data = node.data();
        let position = data.sourcepos;
        if depth >= MAX_DEPTH {
            for line in position.start.line..=position.end.line {
                let text = self.source.get(line - 1).copied().unwrap_or_default();
                self.emit(vec![Span::styled(text.to_owned(), self.base)], "");
            }
            return;
        }
        match &data.value {
            NodeValue::BlockQuote => {
                self.flush_marker();
                let outer = (self.prefix.clone(), self.quoted);
                self.extend_prefix("│ ");
                self.quoted = true;
                self.blocks(node, depth + 1);
                (self.prefix, self.quoted) = outer;
            }
            NodeValue::List(list) => self.list(node, list, depth),
            NodeValue::Heading(heading) => {
                let style = self.base.add_modifier(match heading.level {
                    1 => Modifier::BOLD | Modifier::UNDERLINED,
                    2 => Modifier::BOLD,
                    _ => Modifier::BOLD | Modifier::ITALIC,
                });
                self.inline_block(node, style);
            }
            NodeValue::CodeBlock(code) => {
                self.flush_marker();
                for line in code.literal.lines() {
                    self.emit_code(line);
                }
            }
            NodeValue::HtmlBlock(html) => {
                for line in html.literal.lines() {
                    self.emit(vec![Span::styled(line.to_owned(), self.base)], "");
                }
            }
            NodeValue::ThematicBreak { .. } => {
                self.flush_marker();
                let rule = "─".repeat(self.width.saturating_sub(self.prefix.width()));
                self.push_verbatim(vec![Span::styled(rule, DIM)], String::new());
            }
            NodeValue::Table(table) => {
                self.flush_marker();
                self.table(node, table);
            }
            _ => self.inline_block(node, self.base),
        }
    }

    fn list(&mut self, node: Node<'_>, list: &NodeList, depth: usize) {
        for (index, item) in node.children().enumerate() {
            if index > 0 {
                self.keep_blank_line(item.data().sourcepos.start.line);
            }
            self.flush_marker();
            let (bullet, mut label) = match (list.list_type, list.delimiter) {
                (ListType::Bullet, _) => ("• ", String::new()),
                (ListType::Ordered, ListDelimType::Period) => ("", format!("{}. ", list.start + index)),
                (ListType::Ordered, ListDelimType::Paren) => ("", format!("{}) ", list.start + index)),
            };
            let hanging = " ".repeat(bullet.width() + label.width());
            if let NodeValue::TaskItem(task) = &item.data().value {
                label.push_str(if task.symbol.is_some() { "[x] " } else { "[ ] " });
            }
            let outer = self.prefix.clone();
            self.marker = Some(Marker {
                prefix: outer.clone(),
                bullet,
                label,
            });
            self.extend_prefix(&hanging);
            self.blocks(item, depth + 1);
            self.flush_marker();
            self.prefix = outer;
        }
    }

    fn inline_block(&mut self, node: Node<'_>, style: Style) {
        for line in self.inline_lines(node, style) {
            self.emit_with_links(line.spans, &line.indent, line.links);
        }
    }

    fn inline_lines(&self, node: Node<'_>, style: Style) -> Vec<InlineLine> {
        let mut lines = vec![InlineLine {
            indent: String::new(),
            spans: Vec::new(),
            links: Vec::new(),
        }];
        for child in node.children() {
            self.inline(child, style, 0, &mut lines);
        }
        lines
    }

    fn inline(&self, node: Node<'_>, style: Style, depth: usize, lines: &mut Vec<InlineLine>) {
        let mut push = |text: &str, style: Style| {
            // Entities such as `&#27;` can bring control characters back.
            let text = text::plain(text).replace('\n', " ");
            if let Some(line) = lines.last_mut()
                && !text.is_empty()
            {
                line.spans.push(Span::styled(text, style));
            }
        };
        let data = node.data();
        let style = match &data.value {
            NodeValue::Text(text) => return push(text, style),
            NodeValue::Code(code) => return push(&code.literal, style.fg(CODE)),
            NodeValue::HtmlInline(html) if !is_line_break(html) => return push(html, style),
            NodeValue::SoftBreak | NodeValue::LineBreak | NodeValue::HtmlInline(_) => {
                let next = node.next_sibling().map(|next| next.data().sourcepos.start.line);
                let indent = next
                    .filter(|line| self.prefix.is_empty() && *line > data.sourcepos.start.line)
                    .and_then(|line| self.source.get(line - 1))
                    .map_or("", |line| {
                        &line[..line.len() - line.trim_start_matches(' ').len()]
                    });
                return lines.push(InlineLine {
                    indent: indent.to_owned(),
                    spans: Vec::new(),
                    links: Vec::new(),
                });
            }
            mark => mark_style(mark, style),
        };
        if depth >= MAX_DEPTH {
            for node in node.descendants() {
                match &node.data().value {
                    NodeValue::Text(text) => push(text, style),
                    NodeValue::Code(code) => push(&code.literal, style),
                    NodeValue::HtmlInline(html) => push(html, style),
                    NodeValue::SoftBreak | NodeValue::LineBreak => push(" ", style),
                    _ => {}
                }
            }
            return;
        }
        let (first_line, first_span) = (lines.len() - 1, lines.last().map_or(0, |line| line.spans.len()));
        let first_width = lines.last().map_or(0, |line| spans_width(&line.spans));
        for child in node.children() {
            self.inline(child, style, depth + 1, lines);
        }
        if let NodeValue::Link(link) | NodeValue::Image(link) = &data.value {
            link_label(lines, &link.url, style, first_line, first_span, first_width);
        }
    }

    fn table(&mut self, node: Node<'_>, table: &NodeTable) {
        let rows: Vec<Vec<Vec<TableLine>>> = node
            .children()
            .enumerate()
            .map(|(row, node)| {
                let style = if row == 0 {
                    self.base.add_modifier(Modifier::BOLD)
                } else {
                    self.base
                };
                node.children()
                    .map(|cell| {
                        let lines = self.inline_lines(cell, style);
                        lines.into_iter().map(|line| (line.spans, line.links)).collect()
                    })
                    .collect()
            })
            .collect();
        let columns = table.alignments.len();
        let available = self
            .width
            .saturating_sub(self.prefix.width() + 3 * columns.saturating_sub(1));
        let Some(widths) = column_widths(&rows, columns, available) else {
            return self.table_as_records(rows);
        };

        let cells: Vec<Vec<Vec<TableLine>>> = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .zip(&widths)
                    .map(|(cell, width)| {
                        cell.into_iter()
                            .flat_map(|(spans, links)| {
                                text::wrap_mapped_with_copy_prefix_and_links(
                                    spans, *width, "", "", "", &links,
                                )
                            })
                            .map(|mapped| (mapped.line.spans, mapped.copy.links))
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let heights: Vec<usize> = cells
            .iter()
            .map(|row| row.iter().map(Vec::len).max().unwrap_or(1))
            .collect();
        let ruled = heights.iter().skip(1).any(|height| *height > 1);
        let rule = widths
            .iter()
            .map(|width| "─".repeat(*width))
            .collect::<Vec<_>>()
            .join("─┼─");
        for (index, (row, height)) in cells.iter().zip(heights).enumerate() {
            if index > 0 && (index == 1 || ruled) {
                self.push_verbatim(vec![Span::styled(rule.clone(), DIM)], rule.clone());
            }
            for line in 0..height {
                let mut spans = Vec::new();
                let mut links = Vec::new();
                for (column, width) in widths.iter().enumerate() {
                    if column > 0 {
                        spans.push(Span::styled(" │ ", DIM));
                    }
                    let content = row.get(column).and_then(|cell| cell.get(line));
                    let (content, content_links) = content.cloned().unwrap_or_default();
                    let space = width.saturating_sub(spans_width(&content));
                    let left = match table.alignments[column] {
                        TableAlignment::Right => space,
                        TableAlignment::Center => space / 2,
                        TableAlignment::Left | TableAlignment::None => 0,
                    };
                    spans.push(Span::raw(" ".repeat(left)));
                    let content_base = spans_width(&spans);
                    spans.extend(content);
                    for mut link in content_links {
                        link.start += content_base;
                        link.end += content_base;
                        links.push(link);
                    }
                    if column + 1 < columns {
                        spans.push(Span::raw(" ".repeat(space - left)));
                    }
                }
                let copied = spans.iter().map(|span| span.content.as_ref()).collect();
                self.push_verbatim_with_links(spans, copied, links);
            }
        }
    }

    fn table_as_records(&mut self, rows: Vec<Vec<Vec<TableLine>>>) {
        let mut rows = rows.into_iter();
        let header = rows.next().unwrap_or_default();
        if rows.len() == 0 {
            for (spans, links) in header.into_iter().flatten() {
                self.emit_with_links(spans, "", links);
            }
            return;
        }
        for (index, row) in rows.enumerate() {
            if index > 0 {
                self.emit(Vec::new(), "");
            }
            for (name, value) in header.iter().zip(row) {
                let (mut spans, mut links) = join_lines(name);
                spans.push(Span::styled(": ", self.base));
                let value_base = spans_width(&spans);
                let (value_spans, value_links) = join_lines(&value);
                spans.extend(value_spans);
                for mut link in value_links {
                    link.start += value_base;
                    link.end += value_base;
                    links.push(link);
                }
                self.emit_with_links(spans, "", links);
            }
        }
    }

    fn keep_blank_line(&mut self, line: usize) {
        let blank = |line: &&str| line.trim_matches([' ', '>']).is_empty();
        let follows_blank = line >= 2 && self.source.get(line - 2).is_some_and(blank);
        if follows_blank && self.marker.is_none() {
            self.emit(Vec::new(), "");
        }
    }

    fn flush_marker(&mut self) {
        if self.marker.is_some() {
            self.emit(Vec::new(), "");
        }
    }

    /// Indentation gives way to the text when the terminal is narrow.
    fn extend_prefix(&mut self, more: &str) {
        if self.prefix.width() + more.width() <= self.width / 2 {
            self.prefix.push_str(more);
        }
    }

    fn emit(&mut self, spans: Spans, indent: &str) {
        self.emit_with_links(spans, indent, Vec::new());
    }

    fn emit_with_links(&mut self, mut spans: Spans, indent: &str, mut links: Vec<text::TextLink>) {
        let rest = format!("{}{indent}", self.prefix);
        let (first, outer) = match self.marker.take() {
            Some(marker) => {
                if !marker.label.is_empty() {
                    let label_width = marker.label.width();
                    spans.insert(0, Span::styled(marker.label, self.base));
                    for link in &mut links {
                        link.start += label_width;
                        link.end += label_width;
                    }
                }
                (format!("{}{}", marker.prefix, marker.bullet), marker.prefix)
            }
            None => (rest.clone(), rest.clone()),
        };
        let copied = if self.quoted { "" } else { &outer };
        self.push_wrapped_with_links(spans, &first, &rest, copied, &links);
    }

    fn emit_code(&mut self, text: &str) {
        let prefix = format!("{}  ", self.prefix);
        let spans = vec![Span::styled(text.to_owned(), self.base.fg(CODE))];
        self.push_wrapped(spans, &prefix, &prefix, "");
    }

    fn push_wrapped(&mut self, spans: Spans, first: &str, rest: &str, copied: &str) {
        self.push_wrapped_with_links(spans, first, rest, copied, &[]);
    }

    fn push_wrapped_with_links(
        &mut self,
        spans: Spans,
        first: &str,
        rest: &str,
        copied: &str,
        links: &[text::TextLink],
    ) {
        let mut lines =
            text::wrap_mapped_with_copy_prefix_and_links(spans, self.width, first, rest, copied, links);
        if self.quoted {
            for mapped in &mut lines {
                mapped.line.spans[0].style = DIM;
            }
        }
        self.lines.extend(lines);
    }

    fn push_verbatim(&mut self, spans: Spans, copied: String) {
        self.push_verbatim_with_links(spans, copied, Vec::new());
    }

    fn push_verbatim_with_links(&mut self, mut spans: Spans, copied: String, links: Vec<text::TextLink>) {
        let prefix_width = if copied.is_empty() {
            self.width
        } else {
            self.prefix.width()
        };
        let style = if self.quoted { DIM } else { self.base };
        spans.insert(0, Span::styled(self.prefix.clone(), style));
        self.lines.push(text::MappedLine {
            line: Line::from(spans),
            copy: text::CopyText {
                prefix_width,
                copied_prefix_width: 0,
                continuation: false,
                leading: String::new(),
                text: copied,
                links,
            },
        });
    }
}

fn mark_style(mark: &NodeValue, style: Style) -> Style {
    match mark {
        NodeValue::Emph(_) => style.add_modifier(Modifier::ITALIC),
        NodeValue::Strong(_) => style.add_modifier(Modifier::BOLD),
        NodeValue::Strikethrough(_) => style.add_modifier(Modifier::CROSSED_OUT),
        NodeValue::Link(_) | NodeValue::Image(_) => style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED),
        _ => style,
    }
}

/// Links what was rendered since the label began, and shows the address unless the label is the address.
fn link_label(
    lines: &mut [InlineLine],
    url: &str,
    style: Style,
    first_line: usize,
    first_span: usize,
    first_width: usize,
) {
    let label: String = lines[first_line..]
        .iter()
        .enumerate()
        .flat_map(|(i, line)| &line.spans[if i == 0 { first_span } else { 0 }..])
        .map(|span| span.content.as_ref())
        .collect();
    let url: Arc<str> = text::plain(url).into();
    if !url.is_empty() {
        for (index, line) in lines.iter_mut().enumerate().skip(first_line) {
            line.links.push(text::TextLink {
                start: if index == first_line { first_width } else { 0 },
                end: spans_width(&line.spans),
                url: url.clone(),
            });
        }
    }
    let line = lines.last_mut().expect("there is always a line");
    if label.is_empty() {
        let start = spans_width(&line.spans);
        line.spans.push(Span::styled(url.to_string(), style));
        let end = spans_width(&line.spans);
        if !url.is_empty() {
            line.links.push(text::TextLink { start, end, url });
        }
    } else if !url.is_empty() && label != url.strip_prefix("mailto:").unwrap_or(url.as_ref()) {
        let start = spans_width(&line.spans) + 2;
        let end = start + url.width();
        line.spans.push(Span::styled(format!(" ({url})"), DIM));
        line.links.push(text::TextLink { start, end, url });
    }
}

/// Narrows the widest columns until the table fits, unless that leaves too little to read.
fn column_widths(rows: &[Vec<Vec<TableLine>>], columns: usize, available: usize) -> Option<Vec<usize>> {
    let mut widths = vec![1; columns];
    for (column, cell) in rows.iter().flat_map(|row| row.iter().enumerate()) {
        let natural = cell.iter().map(|line| spans_width(&line.0)).max().unwrap_or(0);
        widths[column] = widths[column].max(natural.min(available));
    }
    while widths.iter().sum::<usize>() > available {
        match widths.iter_mut().max_by_key(|width| **width) {
            Some(widest) if *widest > MIN_COLUMN => *widest -= 1,
            _ => return None,
        }
    }
    Some(widths)
}

fn join_lines(lines: &[TableLine]) -> (Spans, Vec<text::TextLink>) {
    let mut spans = Vec::new();
    let mut links = Vec::new();
    for (index, (line, line_links)) in lines.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        let base = spans_width(&spans);
        spans.extend(line.iter().cloned());
        for link in line_links {
            links.push(text::TextLink {
                start: base + link.start,
                end: base + link.end,
                url: link.url.clone(),
            });
        }
    }
    (spans, links)
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn is_line_break(html: &str) -> bool {
    let tag = html.trim_start_matches('<').trim_end_matches('>');
    tag.trim_end_matches('/').trim().eq_ignore_ascii_case("br")
}

#[cfg(test)]
mod tests {
    use super::{CODE, DIM, markdown_mapped};
    use crate::text;
    use ratatui::style::{Color, Modifier, Style};
    use unicode_width::UnicodeWidthStr;

    fn render(text: &str, width: usize) -> Vec<String> {
        markdown_mapped(text, width, Style::new())
            .iter()
            .map(|mapped| mapped.line.to_string().trim_end().to_owned())
            .collect()
    }

    fn copied(text: &str, width: usize) -> Vec<String> {
        markdown_mapped(text, width, Style::new())
            .into_iter()
            .map(|mapped| mapped.copy.text)
            .collect()
    }

    fn style_of(text: &str, content: &str) -> Style {
        let lines = markdown_mapped(text, 80, Style::new());
        let mut spans = lines.iter().flat_map(|mapped| &mapped.line.spans);
        spans
            .find(|span| content.contains(span.content.trim()) && !span.content.trim().is_empty())
            .unwrap()
            .style
    }

    #[test]
    fn marks_become_styles() {
        assert_eq!(
            render("# Title\n- a `b` **c** d*e\n```rs\nlet *x*;\n```", 40),
            ["Title", "• a b c d*e", "  let *x*;"]
        );
        let text = "# Title\n\n**bold** *slanted* ~~gone~~ `code`";
        let has = |content, modifier| style_of(text, content).add_modifier.contains(modifier);
        assert!(has("Title", Modifier::BOLD | Modifier::UNDERLINED));
        assert!(has("bold", Modifier::BOLD));
        assert!(has("slanted", Modifier::ITALIC));
        assert!(has("gone", Modifier::CROSSED_OUT));
        assert_eq!(style_of(text, "code").fg, Some(CODE));
    }

    #[test]
    fn emphasis_works_next_to_japanese_punctuation() {
        let text = "**「重要」**です。**「次」**も";
        assert_eq!(render(text, 40), ["「重要」です。「次」も"]);
        assert!(style_of(text, "「重要」").add_modifier.contains(Modifier::BOLD));
        assert!(!style_of(text, "も").add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn literal_marks_stay() {
        assert_eq!(
            render(r"snake_case_name 2 * 3 * 4 \*x\* Vec<u8>", 80),
            ["snake_case_name 2 * 3 * 4 *x* Vec<u8>"]
        );
    }

    #[test]
    fn lists_nest_and_hang() {
        assert_eq!(
            render(
                "3. one two three\n   - inner\n\n     more\n4. next\n\n- [x] done\n- [ ] todo\n-",
                12
            ),
            [
                "3. one two",
                "   three",
                "   • inner",
                "",
                "     more",
                "4. next",
                "",
                "• [x] done",
                "• [ ] todo",
                "•"
            ]
        );
        assert_eq!(copied("1. a\n   - b", 40), ["1. a", "   b"]);
    }

    #[test]
    fn a_blank_line_before_a_container_shows_once() {
        assert_eq!(render("a\n\n> b\n\n- c", 40), ["a", "", "│ b", "", "• c"]);
    }

    #[test]
    fn tabs_after_a_list_marker_are_not_code() {
        assert_eq!(
            render("- \t**a**\n1.\tb\n\n\tcode", 40),
            ["• a", "1. b", "", "   code"]
        );
    }

    #[test]
    fn quotes_and_rules_are_drawn_but_not_copied() {
        let text = "> one\n> two\n>\n> - three\n\n---";
        assert_eq!(
            render(text, 10),
            ["│ one", "│ two", "│", "│ • three", "", "──────────"]
        );
        assert_eq!(copied(text, 10), ["one", "two", "", "three", "", ""]);
    }

    #[test]
    fn code_keeps_its_blank_lines_and_copies_without_the_list_indentation() {
        let text = "1. run\n   ```sh\n   if x\n\n     y\n   ```\n\nopen\n```\nstill **code**";
        assert_eq!(
            render(text, 40),
            [
                "1. run",
                "     if x",
                "",
                "       y",
                "",
                "open",
                "  still **code**"
            ]
        );
        assert_eq!(copied(text, 40)[1..4], ["if x", "", "  y"]);
    }

    #[test]
    fn links_show_where_they_lead() {
        assert_eq!(
            render(
                "[docs](https://a.b) <https://c.d> ![](e.png) [r]\n\n[r]: https://f.g",
                80
            ),
            ["docs (https://a.b) https://c.d e.png r (https://f.g)"]
        );
    }

    #[test]
    fn tables_align_wide_characters() {
        let text = "| 名前 | n |\n|:--|--:|\n| `a` | 1 |\n| 日本語 | 100 |";
        let shown = ["名前   │   n", "───────┼────", "a      │   1", "日本語 │ 100"];
        assert_eq!(render(text, 40), shown);
        assert_eq!(copied(text, 40), shown);
    }

    #[test]
    fn tables_fit_the_width() {
        let text = "| key | value |\n|--|--|\n| a | one two three four |\n| b | x<br>y |";
        assert_eq!(
            render(text, 16),
            [
                "key │ value",
                "────┼───────────",
                "a   │ one two",
                "    │ three four",
                "────┼───────────",
                "b   │ x",
                "    │ y"
            ]
        );
        assert_eq!(
            render(
                "| first | second |\n|--|--|\n| aaaaaaaa | bbbbbbbb |\n| c | d |",
                12
            ),
            [
                "first:",
                "aaaaaaaa",
                "second:",
                "bbbbbbbb",
                "",
                "first: c",
                "second: d"
            ]
        );
    }

    #[test]
    fn records_keep_the_words_of_a_broken_heading_apart() {
        let text = "| First<br>name | b | c |\n|--|--|--|\n| x<br>y | 2 | 3 |";
        assert_eq!(render(text, 12)[..2], ["First name:", "x y"]);
    }

    #[test]
    fn entities_do_not_bring_back_escapes() {
        assert_eq!(render("a&#27;[31mb&#7;&amp;", 40), ["ab&"]);
    }

    #[test]
    fn the_base_style_is_kept() {
        let lines = markdown_mapped("a **b**", 40, DIM);
        assert!(
            lines[0].line.spans[1..]
                .iter()
                .all(|span| span.style.fg == DIM.fg)
        );
    }

    #[test]
    fn hostile_nesting_and_every_streamed_prefix_render() {
        for text in [
            ">".repeat(20_000) + " x",
            "- ".repeat(5_000) + "x",
            "![".repeat(5_000) + "x" + &"](y)".repeat(5_000),
            "*a **b ".repeat(3_000) + &"c** d*".repeat(3_000),
        ] {
            assert!(!render(&text, 40).is_empty());
        }
        let text = "# 見出し\n\n> - **a**\n>   1. `b`\n\n| a | b |\n|--|:-:|\n| [c](d) | e |\n\n```rs\nx\n```\n---\n";
        for (end, _) in text.char_indices() {
            for width in [1, 4, 10, 40] {
                render(&text[..end], width);
            }
        }
    }

    /// The text each link covers, and where it leads.
    fn links(text: &str, width: usize) -> Vec<(String, String)> {
        markdown_mapped(text, width, Style::new())
            .into_iter()
            .flat_map(|mapped| {
                let text = mapped.copy.text;
                let covered = move |link: text::TextLink| {
                    let mut column = 0;
                    let inside = text.chars().filter(|c| {
                        let start = column;
                        column += c.to_string().width();
                        link.start <= start && column <= link.end
                    });
                    (inside.collect(), link.url.to_string())
                };
                mapped.copy.links.into_iter().map(covered)
            })
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |(text, url): &(&str, &str)| (text.to_string(), url.to_string());
        expected.iter().map(owned).collect()
    }

    #[test]
    fn links_cover_their_label_and_their_address() {
        let text = "1. [docs](https://a.b/x.) or ![](https://c.d/i.png.)";
        assert_eq!(
            links(text, 80),
            pairs(&[
                ("docs", "https://a.b/x."),
                ("https://a.b/x.", "https://a.b/x."),
                ("https://c.d/i.png.", "https://c.d/i.png."),
            ])
        );
        let style = style_of(text, "docs");
        assert_eq!(style.fg, Some(Color::Blue));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(links("a ![]() [b]()", 80).is_empty());
    }

    #[test]
    fn links_in_tables_cover_their_label_and_their_address() {
        assert_eq!(
            links("| a | b |\n|--|--|\n| xyz | see [docs](u:d) |", 80),
            pairs(&[("docs", "u:d"), ("u:d", "u:d")])
        );
        let text = "| k<br>[h](u:h) | second | third_ | fourth |\n|--|--|--|--|\n| [v](u:v) | 2 | 3 | 4 |";
        assert_eq!(
            render(text, 32),
            ["k h (u:h): v (u:v)", "second: 2", "third_: 3", "fourth: 4"]
        );
        assert_eq!(
            links(text, 32),
            pairs(&[("h", "u:h"), ("u:h", "u:h"), ("v", "u:v"), ("u:v", "u:v")])
        );
    }

    #[test]
    fn headings_differ_by_level() {
        let modifier = |text| style_of(text, "Title").add_modifier;
        assert_eq!(modifier("# Title"), Modifier::BOLD | Modifier::UNDERLINED);
        assert_eq!(modifier("## Title"), Modifier::BOLD);
        assert_eq!(modifier("### Title"), Modifier::BOLD | Modifier::ITALIC);
    }

    #[test]
    fn html_blocks_are_shown_as_written() {
        assert_eq!(render("<div>\n  x\n</div>", 40), ["<div>", "  x", "</div>"]);
    }

    #[test]
    fn only_real_line_breaks_keep_the_source_indentation() {
        assert_eq!(render("a\n  b", 40), ["a", "  b"]);
        assert_eq!(render("  a<br>b", 40), ["a", "b"]);
        assert_eq!(render("- a\n  b", 40), ["• a", "  b"]);
    }

    #[test]
    fn blank_lines_between_items_stay() {
        assert_eq!(render("- a\n\n- b\n- c", 40), ["• a", "", "• b", "• c"]);
    }

    #[test]
    fn nested_lists_stop_moving_right_at_half_the_width() {
        assert_eq!(
            render("- a\n  - b\n    - c\n      - d\n        - e", 12),
            ["• a", "  • b", "    • c", "      • d", "      • e"]
        );
    }

    #[test]
    fn nesting_beyond_the_limit_shows_the_source() {
        let quotes = ">".repeat(33) + " x";
        assert_eq!(copied(&quotes, 400), [quotes]);
        let items = "- ".repeat(33) + "x";
        assert!(copied(&items, 400).last().unwrap().ends_with(&items));
        let images = "![".repeat(33) + "x `c` <i>\nd" + &"](u)".repeat(33);
        assert!(render(&images, 400)[0].starts_with("x c <i> d (u)"));
    }

    #[test]
    fn table_cells_follow_their_alignment_without_trailing_spaces() {
        let text = "| a | b | c |\n|:-:|--|--|\n| long1 | x | yyy |\n| z | w | v |";
        assert_eq!(
            copied(text, 40),
            [
                "  a   │ b │ c",
                "──────┼───┼────",
                "long1 │ x │ yyy",
                "  z   │ w │ v"
            ]
        );
        assert!(style_of(text, "a").add_modifier.contains(Modifier::BOLD));
        assert!(!style_of(text, "long1").add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_table_becomes_records_before_a_column_gets_narrower_than_six() {
        let text = "| first | second |\n|--|--|\n| aaaaaaaa | bbbbbbbb |";
        assert_eq!(render(text, 15)[0], "first  │ second");
        assert_eq!(render(text, 14)[..2], ["first:", "aaaaaaaa"]);
    }
}
