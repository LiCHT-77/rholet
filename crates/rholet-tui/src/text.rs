use crate::hyperlink;
use ratatui::text::{Line, Span};
use regex::Regex;
use std::{
    iter::{self, Peekable},
    mem,
    str::Chars,
    sync::{Arc, OnceLock},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn plain(text: &str) -> String {
    plain_with_tabs(text, |_| 4)
}

/// Tabs reach the next multiple of four columns, which is how Markdown measures indentation.
pub fn plain_with_tab_stops(text: &str) -> String {
    plain_with_tabs(text, |column| 4 - column % 4)
}

/// Skips what belongs to the escape sequence whose `\x1b` was just read.
fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
    match chars.next() {
        Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
        Some(']') => {
            while let Some(c) = chars.next() {
                if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
        }
        Some(' '..='/') => while chars.next().is_some_and(|c| (' '..='/').contains(&c)) {},
        _ => {}
    }
}

fn strip_controls(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => skip_escape_sequence(&mut chars),
            '\r' if chars.peek() == Some(&'\n') => {}
            // What follows overwrites the line, as progress bars do.
            '\r' => {
                plain.truncate(plain.rfind('\n').map_or(0, |i| i + 1));
            }
            '\t' => plain.push('\t'),
            '\n' => plain.push('\n'),
            c if c.is_control() => {}
            c => plain.push(c),
        }
    }
    plain
}

fn plain_with_tabs(text: &str, tab_width: impl Fn(usize) -> usize) -> String {
    let plain = strip_controls(text);
    if !plain.contains('\t') {
        return hyperlink::strip_internal_markers(plain);
    }

    let mut out = String::with_capacity(plain.len());
    let mut segment_start = 0;
    let mut column = 0;
    for (index, c) in plain.char_indices() {
        match c {
            '\t' => {
                let segment = &plain[segment_start..index];
                column += segment.width();
                out.push_str(segment);
                let width = tab_width(column);
                out.extend(iter::repeat_n(' ', width));
                column += width;
                segment_start = index + 1;
            }
            '\n' => {
                out.push_str(&plain[segment_start..=index]);
                column = 0;
                segment_start = index + 1;
            }
            _ => {}
        }
    }
    out.push_str(&plain[segment_start..]);
    hyperlink::strip_internal_markers(out)
}

pub(crate) fn url_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r#"(?i)(?:(?:https?|ftp)://|mailto:)[^\s<>"']+"#).unwrap())
}

pub(crate) fn trim_url_end(mut url: &str) -> &str {
    loop {
        let trailing = url.ends_with(['.', ',', ';', ':', '!', '?'])
            || (url.ends_with(')') && url.matches(')').count() > url.matches('(').count())
            || (url.ends_with(']') && url.matches(']').count() > url.matches('[').count())
            || (url.ends_with('}') && url.matches('}').count() > url.matches('{').count());
        if !trailing {
            return if url_pattern().is_match(url) { url } else { "" };
        }
        url = &url[..url.len() - 1];
    }
}

fn detect_bare_links(spans: &[Span<'static>], supplied: &[TextLink]) -> Vec<TextLink> {
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    let mut detected = Vec::new();
    for found in url_pattern().find_iter(&text) {
        let raw_start = text[..found.start()].width();
        let raw_end = raw_start + found.as_str().width();
        if supplied
            .iter()
            .any(|link| link.start < raw_end && raw_start < link.end)
        {
            continue;
        }
        let url = trim_url_end(found.as_str());
        if url.is_empty() || !url.is_ascii() {
            continue;
        }
        detected.push(TextLink {
            start: raw_start,
            end: raw_start + url.width(),
            url: url.into(),
        });
    }
    detected
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextLink {
    /// Start and end are display columns within the accompanying text.
    pub start: usize,
    pub end: usize,
    pub url: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyText {
    pub prefix_width: usize,
    pub copied_prefix_width: usize,
    /// Whether this row continues a logical line from the row above.
    pub continuation: bool,
    pub leading: String,
    pub text: String,
    /// Renderer-supplied links, as display columns within `text`.
    pub links: Vec<TextLink>,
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
    input_start: usize,
}

fn slice_links(
    links: &[TextLink],
    input_start: usize,
    input_end: usize,
    copied_base: usize,
) -> Vec<TextLink> {
    links
        .iter()
        .filter_map(|link| {
            let start = link.start.max(input_start);
            let end = link.end.min(input_end);
            (start < end).then(|| TextLink {
                start: copied_base + start - input_start,
                end: copied_base + end - input_start,
                url: link.url.clone(),
            })
        })
        .collect()
}

fn flush_wrapped(
    lines: &mut Vec<MappedLine>,
    line: &mut Vec<Span<'static>>,
    rest: &str,
    prefix_width: usize,
    copy: &mut CopyState,
    links: &[TextLink],
    input_end: usize,
) {
    let rendered = Line::from(mem::replace(line, vec![Span::raw(rest.to_owned())]));
    let row_links = slice_links(links, copy.input_start, input_end, copy.copied_prefix_width);
    lines.push(MappedLine {
        line: rendered,
        copy: CopyText {
            prefix_width,
            copied_prefix_width: copy.copied_prefix_width,
            continuation: copy.continuation,
            leading: mem::take(&mut copy.leading),
            text: mem::take(&mut copy.text),
            links: row_links,
        },
    });
    copy.input_start = input_end;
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
    wrap_mapped_with_copy_prefix_and_links(spans, width, first, rest, copy_prefix, &[])
}

pub fn wrap_mapped_with_copy_prefix_and_links(
    spans: Vec<Span<'static>>,
    width: usize,
    first: &str,
    rest: &str,
    copy_prefix: &str,
    links: &[TextLink],
) -> Vec<MappedLine> {
    debug_assert!(first.starts_with(copy_prefix));
    let width = width.max(first.width().max(rest.width()) + 2);
    // Detect bare URLs before viewport clipping can split the logical line. Every
    // wrapped fragment then carries the complete target instead of re-guessing it
    // from the visible slice.
    let mut all_links = links.to_vec();
    all_links.extend(detect_bare_links(&spans, links));
    let links = &all_links;
    let mut lines = Vec::new();
    let mut line = vec![Span::raw(first.to_owned())];
    let mut column = first.width();
    let mut prefix_width = first.width();
    let mut copy = CopyState {
        copied_prefix_width: copy_prefix.width(),
        continuation: false,
        leading: String::new(),
        text: copy_prefix.to_owned(),
        input_start: 0,
    };
    let mut input_column = 0;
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
                    &mut copy,
                    links,
                    input_column,
                );
                column = rest.width();
                prefix_width = rest.width();
                copy.continuation = true;
                copy.copied_prefix_width = 0;
                fresh = true;
                if word.trim().is_empty() {
                    input_column += wide;
                    copy.input_start = input_column;
                    copy.leading = word.to_owned();
                    continue;
                }
            }
            if column + wide <= width {
                line.push(Span::styled(word.to_owned(), span.style));
                copy.text.push_str(word);
                column += wide;
                input_column += wide;
            } else {
                for grapheme in word.graphemes(true) {
                    let grapheme_width = grapheme.width();
                    if column + grapheme_width > width {
                        flush_wrapped(
                            &mut lines,
                            &mut line,
                            rest,
                            prefix_width,
                            &mut copy,
                            links,
                            input_column,
                        );
                        column = rest.width();
                        prefix_width = rest.width();
                        copy.continuation = true;
                        copy.copied_prefix_width = 0;
                    }
                    line.push(Span::styled(grapheme.to_owned(), span.style));
                    copy.text.push_str(grapheme);
                    column += grapheme_width;
                    input_column += grapheme_width;
                }
            }
            fresh = false;
        }
    }
    let rendered = Line::from(line);
    let row_links = slice_links(links, copy.input_start, input_column, copy.copied_prefix_width);
    lines.push(MappedLine {
        line: rendered,
        copy: CopyText {
            prefix_width,
            copied_prefix_width: copy.copied_prefix_width,
            continuation: copy.continuation,
            leading: copy.leading,
            text: copy.text,
            links: row_links,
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
    use super::{
        TextLink, plain, plain_with_tab_stops, wrap, wrap_mapped, wrap_mapped_with_copy_prefix,
        wrap_mapped_with_copy_prefix_and_links,
    };
    use crate::hyperlink;
    use ratatui::text::{Line, Span};
    use std::sync::Arc;

    #[test]
    fn plain_preserves_regional_tags_in_flags() {
        let scotland = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
        assert_eq!(plain(scotland), scotland);
    }

    #[test]
    fn emoji_ligatures_do_not_change_tab_stops() {
        let family = "👨‍👩‍👧‍👦";
        assert_eq!(
            plain_with_tab_stops(&format!("{family}\tx")),
            format!("{family}  x")
        );
    }

    #[test]
    fn regional_tags_do_not_change_tab_stops() {
        let scotland = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
        assert_eq!(
            plain_with_tab_stops(&format!("{scotland}\tx")),
            format!("{scotland}  x")
        );
    }

    #[test]
    fn plain_removes_internal_hyperlink_marker_sequences() {
        let marker = hyperlink::hyperlink_marker(3);
        assert_eq!(plain(&format!("a{marker}b")), "ab");
    }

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
    fn link_ranges_follow_text_across_wrapping() {
        let url = "https://example.com/a.";
        let text = format!("see {url} now");
        let start = text.find(url).unwrap();
        let lines = wrap_mapped_with_copy_prefix_and_links(
            vec![Span::raw(text)],
            12,
            "  ",
            "  ",
            "  ",
            &[TextLink {
                start,
                end: start + url.len(),
                url: url.into(),
            }],
        );
        let fragments: String = lines
            .iter()
            .flat_map(|line| {
                line.copy
                    .links
                    .iter()
                    .map(|link| line.copy.text[link.start..link.end].to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(fragments, url);
    }

    #[test]
    fn wrapped_bare_link_rows_share_one_target_allocation() {
        let url = "https://example.com/a/rather/long/path";
        let lines = wrap_mapped(vec![Span::raw(format!("see {url} now"))], 12, "", "");
        let urls: Vec<_> = lines
            .iter()
            .flat_map(|line| line.copy.links.iter().map(|link| &link.url))
            .collect();
        assert!(urls.len() > 1);
        assert!(urls.windows(2).all(|pair| Arc::ptr_eq(pair[0], pair[1])));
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
    fn character_set_selections_leave_no_letters_behind() {
        assert_eq!(plain("\x1b(B\x1b[mdone\x1b(0\x1b)A."), "done.");
    }

    #[test]
    fn a_scheme_without_an_address_is_not_a_link() {
        let line = "an https://... or mailto:. address, as in https://a.b.";
        let lines = wrap_mapped(vec![Span::raw(line)], 80, "", "");
        assert_eq!(
            lines[0].copy.links,
            [TextLink {
                start: 42,
                end: 53,
                url: "https://a.b".into(),
            }]
        );
    }

    #[test]
    fn titles_and_other_terminal_commands_are_removed_whole() {
        assert_eq!(plain("\x1b]0;a\\b\x1b\\c\x1b]0;\\x\x07d"), "cd");
    }

    #[test]
    fn every_tab_on_a_line_reaches_its_own_stop() {
        assert_eq!(plain_with_tab_stops("a\tbc\td\n\te"), "a   bc  d\n    e");
    }

    fn links(text: &str, width: usize, supplied: &[TextLink]) -> Vec<(String, String)> {
        wrap_mapped_with_copy_prefix_and_links(vec![Span::raw(text.to_owned())], width, "", "", "", supplied)
            .iter()
            .flat_map(|line| &line.copy.links)
            .map(|link| (format!("{}..{}", link.start, link.end), link.url.to_string()))
            .collect()
    }

    fn link(start: usize, end: usize, url: &str) -> TextLink {
        TextLink {
            start,
            end,
            url: url.into(),
        }
    }

    #[test]
    fn bare_links_end_before_the_brackets_around_them() {
        for (text, url) in [
            ("(https://a.b/x)", "https://a.b/x"),
            ("[https://a.b/x].", "https://a.b/x"),
            ("{https://a.b/x},", "https://a.b/x"),
            ("https://a.b/x[1]", "https://a.b/x[1]"),
            ("https://a.b/{id}", "https://a.b/{id}"),
            ("[https://a.b/x[1]]", "https://a.b/x[1]"),
            ("{https://a.b/{id}}", "https://a.b/{id}"),
        ] {
            let found: Vec<_> = links(text, 80, &[]).into_iter().map(|link| link.1).collect();
            assert_eq!(found, [url], "{text}");
        }
        assert!(links("https://a.b/日本", 80, &[]).is_empty());
    }

    #[test]
    fn bare_links_are_found_next_to_supplied_ones_but_not_inside_them() {
        let text = "docshttps://a.b\"more\"";
        let supplied = [link(0, 4, "x:docs"), link(15, 21, "x:more")];
        assert_eq!(
            links(text, 80, &supplied),
            [
                ("0..4".into(), "x:docs".into()),
                ("15..21".into(), "x:more".into()),
                ("4..15".into(), "https://a.b".into()),
            ]
        );
        assert_eq!(
            links(text, 80, &[link(14, 21, "x:more")]),
            [("14..21".into(), "x:more".into())]
        );
    }

    #[test]
    fn links_keep_their_columns_when_a_space_is_dropped_at_a_wrap() {
        assert_eq!(
            links(
                "aaaa bbbb cccc",
                4,
                &[link(0, 4, "x:a"), link(5, 9, "x:b"), link(10, 14, "x:c")]
            ),
            [
                ("0..4".into(), "x:a".into()),
                ("0..4".into(), "x:b".into()),
                ("0..4".into(), "x:c".into()),
            ]
        );
    }

    #[test]
    fn a_wide_character_fits_however_narrow_the_terminal_is() {
        assert_eq!(text(&wrap(vec![Span::raw("日本")], 1, "", "")), ["日", "本"]);
    }
}
