use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn plain(text: &str) -> String {
    plain_with_tabs(text, |_| 4)
}

/// Tabs reach the next multiple of four columns, which is how Markdown measures indentation.
pub fn plain_with_tab_stops(text: &str) -> String {
    plain_with_tabs(text, |column| 4 - column % 4)
}

fn plain_with_tabs(text: &str, tab_width: impl Fn(usize) -> usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut column = 0;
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
            '\r' => {
                out.truncate(out.rfind('\n').map_or(0, |i| i + 1));
                column = 0;
            }
            '\t' => {
                let width = tab_width(column);
                out.extend(std::iter::repeat_n(' ', width));
                column += width;
            }
            '\n' => {
                out.push('\n');
                column = 0;
            }
            c if c.is_control() => {}
            c => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyText {
    pub prefix_width: usize,
    pub copied_prefix_width: usize,
    /// Whether this row continues a logical line from the row above.
    pub continuation: bool,
    /// Whether the logical line continues on the next rendered row.
    pub continues_below: bool,
    pub leading: String,
    pub text: String,
    /// Link destinations supplied by the renderer for this logical line.
    pub urls: Vec<String>,
}

#[derive(Clone)]
pub struct MappedLine {
    pub line: Line<'static>,
    pub copy: CopyText,
}

struct CopyState {
    copied_prefix_width: usize,
    continuation: bool,
    leading: String,
    text: String,
    urls: Vec<String>,
}

fn flush_wrapped(
    lines: &mut Vec<MappedLine>,
    line: &mut Vec<Span<'static>>,
    rest: &str,
    prefix_width: usize,
    copy: &mut CopyState,
) {
    let rendered = Line::from(std::mem::replace(line, vec![Span::raw(rest.to_owned())]));
    lines.push(MappedLine {
        line: rendered,
        copy: CopyText {
            prefix_width,
            copied_prefix_width: copy.copied_prefix_width,
            continuation: copy.continuation,
            continues_below: true,
            leading: std::mem::take(&mut copy.leading),
            text: std::mem::take(&mut copy.text),
            urls: copy.urls.clone(),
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
    wrap_mapped_with_copy_prefix_and_urls(spans, width, first, rest, copy_prefix, &[])
}

pub fn wrap_mapped_with_copy_prefix_and_urls(
    spans: Vec<Span<'static>>,
    width: usize,
    first: &str,
    rest: &str,
    copy_prefix: &str,
    urls: &[String],
) -> Vec<MappedLine> {
    debug_assert!(first.starts_with(copy_prefix));
    let width = width.max(first.width().max(rest.width()) + 2);
    let mut lines = Vec::new();
    let mut line = vec![Span::raw(first.to_owned())];
    let mut column = first.width();
    let mut prefix_width = first.width();
    let mut copy = CopyState {
        copied_prefix_width: copy_prefix.width(),
        continuation: false,
        leading: String::new(),
        text: copy_prefix.to_owned(),
        urls: urls.to_vec(),
    };
    let mut fresh = true;
    for span in spans {
        for word in span.content.split_word_bounds() {
            let wide = word.width();
            if column + wide > width && !fresh {
                flush_wrapped(&mut lines, &mut line, rest, prefix_width, &mut copy);
                column = rest.width();
                prefix_width = rest.width();
                copy.continuation = true;
                copy.copied_prefix_width = 0;
                fresh = true;
                if word.trim().is_empty() {
                    copy.leading = word.to_owned();
                    continue;
                }
            }
            if column + wide <= width {
                line.push(Span::styled(word.to_owned(), span.style));
                copy.text.push_str(word);
                column += wide;
            } else {
                for grapheme in word.graphemes(true) {
                    if column + grapheme.width() > width {
                        flush_wrapped(&mut lines, &mut line, rest, prefix_width, &mut copy);
                        column = rest.width();
                        prefix_width = rest.width();
                        copy.continuation = true;
                        copy.copied_prefix_width = 0;
                    }
                    line.push(Span::styled(grapheme.to_owned(), span.style));
                    copy.text.push_str(grapheme);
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
            copied_prefix_width: copy.copied_prefix_width,
            continuation: copy.continuation,
            continues_below: false,
            leading: copy.leading,
            text: copy.text,
            urls: copy.urls,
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
}
