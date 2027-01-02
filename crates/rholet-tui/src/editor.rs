use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::mem;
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
    draft: String,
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
        self.draft.clear();
    }

    pub fn take(&mut self) -> String {
        let text = mem::take(&mut self.text);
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
            if self.recalled.is_none() {
                self.draft = mem::take(&mut self.text);
            }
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
                let draft = mem::take(&mut self.draft);
                self.set(draft);
                self.recalled = None;
            }
        }
    }

    fn recall(&mut self, index: usize) {
        self.set(self.history[index].clone());
        self.recalled = Some(index);
    }

    /// Returns whether the key edits text or moves the cursor.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => return self.control_key(c),
            KeyCode::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            KeyCode::Up => self.up(),
            KeyCode::Down => self.down(),
            _ => return false,
        }
        true
    }

    fn control_key(&mut self, c: char) -> bool {
        match c {
            'a' => self.home(),
            'e' => self.end(),
            'b' => self.left(),
            'f' => self.right(),
            'd' => self.delete(),
            'h' => self.backspace(),
            'w' => self.delete_word(),
            'u' => self.delete_to_line_start(),
            'k' => self.delete_to_line_end(),
            _ => return false,
        }
        true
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
    use super::{Editor, MAX_HISTORY};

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
        assert_eq!(e.text(), "a|b\nc");
    }

    #[test]
    fn a_draft_comes_back_after_looking_through_history() {
        let mut e = editor("one");
        e.take();
        e.insert("two");
        e.take();
        e.insert("unsent draft");
        e.up();
        e.up();
        assert_eq!(e.text(), "one");
        e.down();
        assert_eq!(e.text(), "two");
        e.down();
        assert_eq!(e.text(), "unsent draft");
        e.down();
        assert_eq!(e.text(), "unsent draft");
        e.up();
        e.take();
        e.up();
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
        assert_eq!(e.layout(10), (vec!["a    bc".into(), "123456".into()], (1, 6)));
        e.up();
        assert_eq!(e.layout(10).1, (0, 6));
        assert_eq!(e.text(), "a\tb\u{1b}c\n123456");
    }

    #[test]
    fn line_keys_stay_on_the_current_line() {
        let mut e = editor("first\n日本 two\nlast");
        e.up();
        e.insert("|");
        assert_eq!(e.text(), "first\n日本| two\nlast");
        e.backspace();
        e.home();
        e.insert("<");
        e.end();
        e.insert(">");
        assert_eq!(e.text(), "first\n<日本 two>\nlast");
        e.home();
        e.right();
        e.right();
        e.delete_to_line_end();
        assert_eq!(e.text(), "first\n<日\nlast");
        assert_eq!(e.cursor(), 10);
        e.delete_to_line_start();
        assert_eq!(e.text(), "first\n\nlast");
    }

    #[test]
    fn down_keeps_the_column_and_then_returns_to_newer_prompts() {
        let mut e = Editor::default();
        for prompt in ["one", "two"] {
            e.insert(prompt);
            assert!(!e.is_empty());
            e.take();
            assert!(e.is_empty());
        }
        let mut press = |key: fn(&mut Editor)| {
            key(&mut e);
            e.text().to_owned()
        };
        assert_eq!(press(Editor::up), "two");
        assert_eq!(press(Editor::up), "one");
        assert_eq!(press(Editor::up), "one");
        assert_eq!(press(Editor::down), "two");
        assert_eq!(press(Editor::down), "");
        assert_eq!(press(Editor::down), "");

        let mut e = editor("abc\n日本語");
        e.up();
        e.left();
        e.down();
        e.insert("|");
        assert_eq!(e.text(), "abc\n日|本語");
    }

    fn remembered(e: &mut Editor) -> Vec<String> {
        let mut prompts: Vec<String> = Vec::new();
        loop {
            e.up();
            if prompts.last().is_some_and(|last| last == e.text()) {
                e.clear();
                return prompts;
            }
            prompts.push(e.text().to_owned());
        }
    }

    #[test]
    fn history_skips_repeats_and_drops_the_oldest_when_it_grows_too_large() {
        let mut e = Editor::default();
        let mut send = |text: &str| {
            e.set(text);
            assert_eq!(e.take(), text);
            remembered(&mut e)
        };
        let half = |c: &str| c.repeat(128 * 1024);
        send("x");
        assert_eq!(send("a"), ["a", "x"]);
        assert_eq!(send("a"), ["a", "x"]);
        assert_eq!(send(&"z".repeat(256 * 1024 + 1)), ["a", "x"]);
        send(&half("b"));
        assert_eq!(send(&half("c")), [half("c"), half("b")]);
        assert_eq!(send("d"), ["d".to_owned(), half("c")]);
        assert_eq!(send(&half("e")), [half("e"), "d".to_owned()]);
    }

    #[test]
    fn long_words_wrap_and_the_cursor_follows() {
        let mut e = editor("abcdefgh");
        for _ in 0..3 {
            e.left();
        }
        assert_eq!(e.layout(4), (vec!["abcd".into(), "efgh".into()], (1, 1)));
    }
}
