use ratatui::{
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' if chars.peek() == Some(&'\n') => {}
            // What follows overwrites the line, as progress bars do.
            '\r' => out.truncate(out.rfind('\n').map_or(0, |i| i + 1)),
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyText {
    pub prefix_width: usize,
    pub copied_prefix_width: usize,
    pub continuation: bool,
    pub leading: String,
    pub text: String,
}

#[derive(Clone)]
pub struct MappedLine {
    pub line: Line<'static>,
    pub copy: CopyText,
}

fn flush_wrapped(
    lines: &mut Vec<MappedLine>,
    line: &mut Vec<Span<'static>>,
    rest: &str,
    prefix_width: usize,
    copied_prefix_width: usize,
    continuation: bool,
    leading: &mut String,
    copy: &mut String,
) {
    let rendered = Line::from(std::mem::replace(line, vec![Span::raw(rest.to_owned())]));
    lines.push(MappedLine {
        line: rendered,
        copy: CopyText {
            prefix_width,
            copied_prefix_width,
            continuation,
            leading: std::mem::take(leading),
            text: std::mem::take(copy),
        },
    });
}

pub fn wrap_mapped(spans: Vec<Span<'static>>, width: usize, first: &str, rest: &str) -> Vec<MappedLine> {
    wrap_mapped_with_copy_prefix(spans, width, first, rest, "")
}

pub fn wrap_mapped_with_copy_prefix(
    spans: Vec<Span<'static>>,
    width: usize,
    first: &str,
    rest: &str,
    copy_prefix: &str,
) -> Vec<MappedLine> {
    debug_assert!(first.starts_with(copy_prefix));
    let width = width.max(first.width() + 2);
    let mut lines = Vec::new();
    let mut line = vec![Span::raw(first.to_owned())];
    let mut column = first.width();
    let mut prefix_width = first.width();
    let mut copied_prefix_width = copy_prefix.width();
    let mut continuation = false;
    let mut leading = String::new();
    let mut copy = copy_prefix.to_owned();
    let mut fresh = true;
    for span in spans {
        for word in span.content.split_word_bounds() {
            let wide = word.width();
            if column + wide > width && !fresh {
                flush_wrapped(
                    &mut lines,
                    &mut line,
                    rest,
                    prefix_width,
                    copied_prefix_width,
                    continuation,
                    &mut leading,
                    &mut copy,
                );
                column = rest.width();
                prefix_width = rest.width();
                continuation = true;
                copied_prefix_width = 0;
                fresh = true;
                if word.trim().is_empty() {
                    leading = word.to_owned();
                    continue;
                }
            }
            if column + wide <= width {
                line.push(Span::styled(word.to_owned(), span.style));
                copy.push_str(word);
                column += wide;
            } else {
                for grapheme in word.graphemes(true) {
                    if column + grapheme.width() > width {
                        flush_wrapped(
                            &mut lines,
                            &mut line,
                            rest,
                            prefix_width,
                            copied_prefix_width,
                            continuation,
                            &mut leading,
                            &mut copy,
                        );
                        column = rest.width();
                        prefix_width = rest.width();
                        continuation = true;
                        copied_prefix_width = 0;
                    }
                    line.push(Span::styled(grapheme.to_owned(), span.style));
                    copy.push_str(grapheme);
                    column += grapheme.width();
                }
            }
            fresh = false;
        }
    }
    let rendered = Line::from(line);
    lines.push(MappedLine {
        line: rendered,
        copy: CopyText {
            prefix_width,
            copied_prefix_width,
            continuation,
            leading,
            text: copy,
        },
    });
    lines
}

#[cfg(test)]
pub fn wrap(spans: Vec<Span<'static>>, width: usize, first: &str, rest: &str) -> Vec<Line<'static>> {
    wrap_mapped(spans, width, first, rest)
        .into_iter()
        .map(|mapped| mapped.line)
        .collect()
}

fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(['`', '*']) {
        let marker = if rest[start..].starts_with("**") {
            "**"
        } else {
            &rest[start..=start]
        };
        let body = &rest[start + marker.len()..];
        let end = body.find(marker).filter(|end| *end > 0 && marker != "*");
        spans.push(Span::styled(rest[..start].to_owned(), base));
        rest = match end {
            Some(end) => {
                let style = if marker == "`" {
                    base.fg(Color::Cyan)
                } else {
                    base.add_modifier(Modifier::BOLD)
                };
                spans.push(Span::styled(body[..end].to_owned(), style));
                &body[end + marker.len()..]
            }
            None => {
                spans.push(Span::styled(marker.to_owned(), base));
                body
            }
        };
    }
    spans.push(Span::styled(rest.to_owned(), base));
    spans.retain(|s| !s.content.is_empty());
    spans
}

pub fn markdown_mapped(text: &str, width: usize) -> Vec<MappedLine> {
    let mut lines = Vec::new();
    let mut in_code = false;
    for raw in plain(text).lines() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            lines.extend(wrap_mapped(
                vec![raw.to_owned().fg(Color::Cyan)],
                width,
                "  ",
                "  ",
            ));
            continue;
        }
        let indent = " ".repeat(raw.len() - trimmed.len());
        let level = trimmed.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&level) && trimmed[level..].starts_with(' ') {
            lines.extend(wrap_mapped(
                inline(trimmed[level..].trim(), Style::new().bold()),
                width,
                "",
                "",
            ));
        } else if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            lines.extend(wrap_mapped_with_copy_prefix(
                inline(item, Style::new()),
                width,
                &format!("{indent}• "),
                &format!("{indent}  "),
                &indent,
            ));
        } else {
            lines.extend(wrap_mapped_with_copy_prefix(
                inline(trimmed, Style::new()),
                width,
                &indent,
                &indent,
                &indent,
            ));
        }
    }
    lines
}

#[cfg(test)]
pub fn markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    markdown_mapped(text, width)
        .into_iter()
        .map(|mapped| mapped.line)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn plain_text_has_no_escapes_and_keeps_only_the_last_progress() {
        assert_eq!(
            plain("\x1b[31mred\x1b[0m\t\x1b]0;title\x07x\r\n10%\r20%\r99%\x07"),
            "red    x\n99%"
        );
    }

    #[test]
    fn wraps_between_words_and_splits_what_does_not_fit() {
        let wrapped = |s: &str, width| text(&wrap(vec![Span::raw(s.to_owned())], width, "- ", "  "));
        assert_eq!(wrapped("one two three", 9), ["- one two", "  three"]);
        assert_eq!(wrapped("abcdefghij", 6), ["- abcd", "  efgh", "  ij"]);
        assert_eq!(wrapped("日本語", 6), ["- 日本", "  語"]);
        assert_eq!(wrapped("", 6), ["- "]);
    }

    #[test]
    fn mapped_wrapping_keeps_the_logical_text_together() {
        let lines = wrap_mapped(vec![Span::raw("one two three".to_owned())], 9, "- ", "  ");
        assert_eq!(lines[0].copy.text, "one two");
        assert!(!lines[0].copy.continuation);
        assert_eq!(lines[1].copy.leading, " ");
        assert_eq!(lines[1].copy.text, "three");
        assert!(lines[1].copy.continuation);
        assert_eq!(lines[0].copy.prefix_width, 2);
    }

    #[test]
    fn copied_prefix_is_kept_without_copying_generated_prefix() {
        let lines =
            wrap_mapped_with_copy_prefix(vec![Span::raw("nested".to_owned())], 20, "  • ", "    ", "  ");
        assert_eq!(lines[0].copy.text, "  nested");
        assert_eq!(lines[0].copy.prefix_width, 4);
        assert_eq!(lines[0].copy.copied_prefix_width, 2);
    }

    #[test]
    fn mapped_wrapping_reconstructs_the_logical_line() {
        for text in [
            "one two three",
            "abcdefghij",
            "日本語",
            "one  two   three",
            "a verylongwordthatsplits here",
        ] {
            let lines = wrap_mapped(vec![Span::raw(text.to_owned())], 9, "", "");
            let mut reconstructed = String::new();
            for line in &lines {
                if line.copy.continuation {
                    reconstructed.push_str(&line.copy.leading);
                }
                reconstructed.push_str(&line.copy.text);
            }
            assert_eq!(reconstructed, text);
        }
    }

    #[test]
    fn markdown_marks_become_styles() {
        let lines = markdown("# Title\n- a `b` **c** d*e\n```rs\nlet *x*;\n```", 40);
        assert_eq!(text(&lines), ["Title", "• a b c d*e", "  let *x*;"]);
        assert!(lines[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
    }
}
