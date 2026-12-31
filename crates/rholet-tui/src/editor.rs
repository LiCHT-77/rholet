use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_HISTORY: usize = 200;
const MAX_HISTORY_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub struct Editor {
    text: String,
    cursor: usize,
    history: Vec<String>,
    history_bytes: usize,
    recalled: Option<usize>,
}

/// Ratatui draws no control characters, so tabs need their room spelled out.
fn shown(grapheme: &str) -> &str {
    match grapheme {
        "\t" => "    ",
        _ if grapheme.contains(char::is_control) => "",
        _ => grapheme,
    }
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.set("");
        self.recalled = None;
    }

    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.clear();
        if self.history.last() != Some(&text) && text.len() <= MAX_HISTORY_BYTES {
            self.history_bytes += text.len();
            self.history.push(text.clone());
            while self.history.len() > MAX_HISTORY || self.history_bytes > MAX_HISTORY_BYTES {
                self.history_bytes -= self.history.remove(0).len();
            }
        }
        text
    }

    pub fn insert(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
    }

    fn before(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn after(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn word_start(&self) -> usize {
        let head = self.text[..self.cursor].trim_end();
        head.rfind(char::is_whitespace)
            .map_or(0, |i| i + head[i..].chars().next().map_or(0, char::len_utf8))
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn remove(&mut self, from: usize, to: usize) {
        self.text.replace_range(from..to, "");
        self.cursor = from;
    }

    pub fn backspace(&mut self) {
        self.remove(self.before(), self.cursor);
    }
    pub fn delete(&mut self) {
        self.remove(self.cursor, self.after());
    }
    pub fn delete_word(&mut self) {
        self.remove(self.word_start(), self.cursor);
    }
    pub fn delete_to_line_start(&mut self) {
        self.remove(self.line_start(), self.cursor);
    }
    pub fn delete_to_line_end(&mut self) {
        self.remove(self.cursor, self.line_end());
    }
    pub fn left(&mut self) {
        self.cursor = self.before();
    }
    pub fn right(&mut self) {
        self.cursor = self.after();
    }
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }
    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    fn column(&self) -> usize {
        self.text[self.line_start()..self.cursor]
            .graphemes(true)
            .map(|grapheme| shown(grapheme).width())
            .sum()
    }

    fn move_to(&mut self, start: usize, column: usize) {
        let mut width = 0;
        self.cursor = start;
        for grapheme in self.text[start..].graphemes(true) {
            width += shown(grapheme).width();
            if grapheme == "\n" || width > column {
                break;
            }
            self.cursor += grapheme.len();
        }
    }

    pub fn up(&mut self) {
        let start = self.line_start();
        if start > 0 {
            let column = self.column();
            self.cursor = start - 1;
            self.move_to(self.line_start(), column);
        } else if let Some(index) = self.recalled.unwrap_or(self.history.len()).checked_sub(1) {
            self.recall(index);
        }
    }

    pub fn down(&mut self) {
        let end = self.line_end();
        if end < self.text.len() {
            self.move_to(end + 1, self.column());
        } else if let Some(index) = self.recalled {
            if index + 1 < self.history.len() {
                self.recall(index + 1);
            } else {
                self.clear();
            }
        }
    }

    fn recall(&mut self, index: usize) {
        self.set(self.history[index].clone());
        self.recalled = Some(index);
    }

    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let mut rows = vec![String::new()];
        let mut column = 0;
        let mut cursor = (0, 0);
        for (i, grapheme) in self.text.grapheme_indices(true) {
            let visible = shown(grapheme);
            let wide = visible.width();
            if grapheme != "\n" && column + wide > width {
                rows.push(String::new());
                column = 0;
            }
            if i <= self.cursor {
                cursor = (rows.len() - 1, column);
            }
            if grapheme == "\n" {
                rows.push(String::new());
                column = 0;
            } else {
                rows.last_mut().expect("there is always a row").push_str(visible);
                column += wide;
            }
        }
        if self.cursor == self.text.len() {
            if column >= width {
                rows.push(String::new());
                column = 0;
            }
            cursor = (rows.len() - 1, column);
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::default();
        editor.insert(text);
        editor
    }

    #[test]
    fn edits_whole_characters() {
        let mut e = editor("a日👨‍👩‍👧");
        e.backspace();
        assert_eq!(e.text(), "a日");
        e.left();
        e.insert("b");
        e.delete();
        assert_eq!(e.text(), "ab");
        let mut e = editor("one 二つ  ");
        e.delete_word();
        assert_eq!(e.text(), "one ");
    }

    #[test]
    fn wraps_wide_characters_and_tracks_the_cursor() {
        let e = editor("日本語ab\nx");
        assert_eq!(
            e.layout(5),
            (vec!["日本".into(), "語ab".into(), "x".into()], (2, 1))
        );
        assert_eq!(
            editor("abcd").layout(4),
            (vec!["abcd".into(), String::new()], (1, 0))
        );
    }

    #[test]
    fn up_and_down_move_between_lines_and_then_through_history() {
        let mut e = editor("first");
        assert_eq!(e.take(), "first");
        e.insert("ab\nc");
        e.up();
        e.insert("|");
        assert_eq!(e.text(), "a|b\nc");
        e.up();
        assert_eq!(e.text(), "first");
        e.down();
        assert_eq!(e.text(), "");
    }

    #[test]
    fn history_is_bounded() {
        let mut e = Editor::default();
        for i in 0..MAX_HISTORY + 20 {
            e.set(format!("prompt {i}"));
            e.take();
        }
        assert_eq!(e.history.len(), MAX_HISTORY);
        assert_eq!(e.history[0], "prompt 20");
    }

    #[test]
    fn the_cursor_stays_in_view_when_an_edit_joins_the_characters_around_it() {
        let mut e = editor("ab\nx🇵");
        e.left();
        e.insert("🇯");
        assert_eq!(e.text(), "ab\nx🇯🇵");
        assert_eq!(e.layout(10), (vec!["ab".into(), "x🇯🇵".into()], (1, 1)));
    }

    #[test]
    fn pasted_tabs_are_shown_as_spaces_and_other_controls_take_no_room() {
        let mut e = editor("a\tb\u{1b}c\n123456");
        assert_eq!(
            e.layout(10),
            (vec!["a    bc".into(), "123456".into()], (1, 6))
        );
        e.up();
        assert_eq!(e.layout(10).1, (0, 6));
        assert_eq!(e.text(), "a\tb\u{1b}c\n123456");
    }
}
