use ratatui::{
    backend::{Backend, ClearType, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
};
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use unicode_width::UnicodeWidthStr;

pub(crate) const OSC8_END: &str = "\x1b]8;;\x07";
const MARKER_START: char = '\u{e0001}';
const TAG_BASE: u32 = 0xe0000;
const MARKER_DIGITS: usize = 8;
const MARKER_BYTES: usize = (MARKER_DIGITS + 1) * 4;

// Hyperlink state is a terminal side effect that Ratatui's cell equality cannot see. IDs
// therefore follow their target across frames; assigning the same ID to a different target
// could leave an unchanged cell opening the old URL. Slots are reused only after a frame in
// which the old target was absent and its cells were overwritten.
#[derive(Default)]
struct HyperlinkRegistry {
    entries: Vec<Option<Arc<str>>>,
    ids: HashMap<Arc<str>, u32>,
    free: Vec<u32>,
    used: Vec<bool>,
}

thread_local! {
    static HYPERLINKS: RefCell<HyperlinkRegistry> = RefCell::new(HyperlinkRegistry::default());
}

pub(crate) fn osc8_start(url: &str) -> String {
    format!("\x1b]8;;{url}\x07")
}

pub(crate) fn begin_hyperlink_frame() {
    HYPERLINKS.with(|links| {
        links.borrow_mut().used.fill(false);
    });
}

pub(crate) fn register_hyperlink(url: Arc<str>) -> u32 {
    HYPERLINKS.with(|links| {
        let mut links = links.borrow_mut();
        if let Some(id) = links.ids.get(url.as_ref()).copied() {
            links.used[id as usize] = true;
            return id;
        }
        let id = links.free.pop().unwrap_or_else(|| {
            let id = links.entries.len() as u32;
            links.entries.push(None);
            links.used.push(false);
            id
        });
        let index = id as usize;
        links.entries[index] = Some(url.clone());
        links.ids.insert(url, id);
        links.used[index] = true;
        id
    })
}

fn finish_hyperlink_frame() {
    HYPERLINKS.with(|links| {
        let mut links = links.borrow_mut();
        for index in 0..links.entries.len() {
            if links.used.get(index).copied().unwrap_or(false) {
                continue;
            }
            if let Some(url) = links.entries[index].take() {
                links.ids.remove(url.as_ref());
                links.free.push(index as u32);
            }
        }
    });
}

fn hyperlink(id: u32) -> Option<Arc<str>> {
    HYPERLINKS.with(|links| links.borrow().entries.get(id as usize)?.clone())
}

pub(crate) fn hyperlink_marker(id: u32) -> String {
    let mut marker = String::with_capacity(MARKER_BYTES);
    marker.push(MARKER_START);
    for shift in (0..MARKER_DIGITS * 4).step_by(4).rev() {
        let digit = ((id >> shift) & 0xf) as u8;
        let ascii = if digit < 10 {
            b'0' + digit
        } else {
            b'A' + digit - 10
        };
        marker.push(char::from_u32(TAG_BASE + u32::from(ascii)).expect("tag characters are valid"));
    }
    marker
}

fn marker_digit(tag: char) -> Option<u8> {
    let ascii = u8::try_from((tag as u32).checked_sub(TAG_BASE)?).ok()?;
    match ascii {
        b'0'..=b'9' => Some(ascii - b'0'),
        b'A'..=b'F' => Some(ascii - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn strip_internal_markers(text: String) -> String {
    if !text.contains(MARKER_START) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != MARKER_START {
            out.push(c);
            continue;
        }
        let mut rest = chars.clone();
        let valid = (0..MARKER_DIGITS).all(|_| rest.next().is_some_and(|tag| marker_digit(tag).is_some()));
        if valid {
            chars = rest;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn is_hyperlink_marked(symbol: &str) -> bool {
    split_marker(symbol).is_some()
}

fn split_marker(symbol: &str) -> Option<(u32, &str)> {
    if symbol.len() < MARKER_BYTES {
        return None;
    }
    let boundary = symbol.len() - MARKER_BYTES;
    if !symbol.is_char_boundary(boundary) {
        return None;
    }
    let (visible, marker) = symbol.split_at(boundary);
    let mut chars = marker.chars();
    if chars.next() != Some(MARKER_START) {
        return None;
    }
    let mut id = 0;
    for _ in 0..MARKER_DIGITS {
        let digit = marker_digit(chars.next()?)?;
        id = (id << 4) | u32::from(digit);
    }
    Some((id, visible))
}

fn adjacent(previous: (u16, u16, &Cell), current: (u16, u16, &Cell)) -> bool {
    let (px, py, previous) = previous;
    let (x, y, _) = current;
    let Some((_, visible)) = split_marker(previous.symbol()) else {
        return false;
    };
    y == py && x == px + visible.width().max(1) as u16
}

fn coalesce_cells<'a>(content: impl Iterator<Item = (u16, u16, &'a Cell)>) -> Vec<(u16, u16, Cell)> {
    let input: Vec<_> = content.collect();
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let (x, y, cell) = input[index];
        let Some((id, _)) = split_marker(cell.symbol()) else {
            output.push((x, y, cell.clone()));
            index += 1;
            continue;
        };
        let mut end = index + 1;
        while end < input.len()
            && split_marker(input[end].2.symbol()).is_some_and(|(next, _)| next == id)
            && adjacent(input[end - 1], input[end])
        {
            end += 1;
        }
        let url = hyperlink(id);
        for (item, &(x, y, cell)) in input.iter().enumerate().take(end).skip(index) {
            let (_, visible) = split_marker(cell.symbol()).expect("the run contains marked cells");
            let mut symbol = String::new();
            if let Some(url) = &url {
                if item == index {
                    symbol.push_str(&osc8_start(url));
                }
                symbol.push_str(visible);
                if item + 1 == end {
                    symbol.push_str(OSC8_END);
                }
            } else {
                symbol.push_str(visible);
            }
            let mut cell = cell.clone();
            cell.set_symbol(&symbol);
            output.push((x, y, cell));
        }
        index = end;
    }
    output
}

/// Coalesces per-cell hyperlink markers before they reach the terminal.
///
/// Ratatui cells cannot carry hyperlink metadata, so the view stores compact zero-width markers in
/// the buffer. This backend expands a contiguous diff run to one OSC 8 open/close pair instead of
/// repeating the full target in every visible character.
pub struct HyperlinkBackend<B> {
    inner: B,
}

impl<B> HyperlinkBackend<B> {
    pub fn new(inner: B) -> Self {
        Self { inner }
    }
}

impl<B: Backend> Backend for HyperlinkBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let cells = coalesce_cells(content);
        let result = self.inner.draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)));
        finish_hyperlink_frame();
        result
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HyperlinkBackend, OSC8_END, begin_hyperlink_frame, coalesce_cells, finish_hyperlink_frame, hyperlink,
        hyperlink_marker, register_hyperlink, split_marker,
    };
    use ratatui::{
        backend::{Backend, ClearType, CrosstermBackend, TestBackend},
        buffer::Cell,
        layout::{Position, Size},
    };
    use std::{
        cell::Cell as Counter,
        io::{self, Write},
        rc::Rc,
        sync::Arc,
    };
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn markers_are_zero_width_and_round_trip() {
        begin_hyperlink_frame();
        let id = register_hyperlink("https://example.com".into());
        let marked = format!("あ{}", hyperlink_marker(id));
        assert_eq!(marked.width(), 2);
        assert_eq!(split_marker(&marked), Some((id, "あ")));
        for id in [0x0123_4567, 0x89ab_cdef, u32::MAX] {
            assert_eq!(split_marker(&hyperlink_marker(id)), Some((id, "")));
        }
    }

    #[test]
    fn unmarked_multibyte_symbols_do_not_panic() {
        let symbol = format!("é{}", "a".repeat(35));
        assert_eq!(split_marker(&symbol), None);
        assert_eq!(split_marker("👨‍👩‍👧‍👦"), None);
    }

    #[test]
    fn ids_follow_their_targets_across_frames() {
        let first: Arc<str> = "https://example.com/first".into();
        let second: Arc<str> = "https://example.com/second".into();
        begin_hyperlink_frame();
        let first_id = register_hyperlink(first.clone());
        let second_id = register_hyperlink(second.clone());
        finish_hyperlink_frame();

        begin_hyperlink_frame();
        assert_eq!(register_hyperlink(second), second_id);
        let third_id = register_hyperlink("https://example.com/third".into());
        finish_hyperlink_frame();

        assert_ne!(second_id, third_id);
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn a_replacement_target_gets_a_different_id_in_the_next_frame() {
        begin_hyperlink_frame();
        let first_id = register_hyperlink("https://example.com/first".into());
        finish_hyperlink_frame();

        begin_hyperlink_frame();
        let second_id = register_hyperlink("https://example.com/second".into());
        finish_hyperlink_frame();

        assert_ne!(first_id, second_id);
    }

    #[test]
    fn contiguous_marked_cells_share_one_target_payload() {
        begin_hyperlink_frame();
        let url: Arc<str> = "https://example.com/a/rather/long/path".into();
        let id = register_hyperlink(url.clone());
        let marker = hyperlink_marker(id);
        let cells: Vec<Cell> = ["a", "b", "c"]
            .into_iter()
            .map(|text| {
                let mut cell = Cell::default();
                cell.set_symbol(&format!("{text}{marker}"));
                cell
            })
            .collect();
        let input = cells.iter().enumerate().map(|(x, cell)| (x as u16, 0, cell));
        let output = coalesce_cells(input);
        let symbols: Vec<_> = output.iter().map(|(_, _, cell)| cell.symbol()).collect();
        assert_eq!(symbols[0].matches(url.as_ref()).count(), 1);
        assert!(symbols[1].starts_with('b'));
        assert!(symbols[1].matches(url.as_ref()).count() == 0);
        assert!(symbols[2].ends_with(OSC8_END));
    }

    #[test]
    fn a_target_gone_for_a_whole_frame_leaves_its_slot_to_the_next_one() {
        let frame = |url: &str| {
            begin_hyperlink_frame();
            let id = register_hyperlink(url.into());
            finish_hyperlink_frame();
            id
        };
        let first = frame("https://example.com/first");
        frame("https://example.com/second");
        assert_eq!(frame("https://example.com/third"), first);
        assert_eq!(hyperlink(first).as_deref(), Some("https://example.com/third"));
    }

    #[test]
    fn only_cells_that_touch_share_a_link() {
        begin_hyperlink_frame();
        let one = hyperlink_marker(register_hyperlink("https://one".into()));
        let two = hyperlink_marker(register_hyperlink("https://two".into()));
        let unknown = hyperlink_marker(u32::MAX);
        let cells = [
            (0, 0, "-", ""),
            (1, 0, "あ", &one),
            (3, 0, "b", &one),
            (5, 0, "c", &one),
            (6, 1, "d", &one),
            (7, 1, "e", &two),
            (8, 1, "f", &unknown),
        ]
        .map(|(x, y, text, marker)| {
            let mut cell = Cell::default();
            cell.set_symbol(&format!("{text}{marker}"));
            (x, y, cell)
        });
        let mut backend = HyperlinkBackend::new(TestBackend::new(10, 2));
        backend
            .draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)))
            .unwrap();
        let shown = cells.map(|(x, y, _)| backend.inner.buffer()[(x, y)].symbol().to_owned());
        assert_eq!(
            shown,
            [
                "-",
                "\x1b]8;;https://one\x07あ",
                "b\x1b]8;;\x07",
                "\x1b]8;;https://one\x07c\x1b]8;;\x07",
                "\x1b]8;;https://one\x07d\x1b]8;;\x07",
                "\x1b]8;;https://two\x07e\x1b]8;;\x07",
                "f",
            ]
        );
    }

    type Terminal<'a> = HyperlinkBackend<CrosstermBackend<&'a mut Vec<u8>>>;

    #[test]
    fn everything_but_links_goes_to_the_terminal_unchanged() {
        let sent = |action: fn(&mut Terminal) -> io::Result<()>| {
            let mut bytes = Vec::new();
            action(&mut HyperlinkBackend::new(CrosstermBackend::new(&mut bytes))).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        assert_eq!(sent(|t| t.append_lines(2)), "\n\n");
        assert_eq!(sent(|t| t.hide_cursor()), "\x1b[?25l");
        assert_eq!(sent(|t| t.show_cursor()), "\x1b[?25h");
        assert_eq!(sent(|t| t.set_cursor_position((3, 4))), "\x1b[5;4H");
        assert_eq!(sent(|t| t.clear()), "\x1b[2J");
        assert_eq!(sent(|t| t.clear_region(ClearType::UntilNewLine)), "\x1b[K");

        let mut backend = HyperlinkBackend::new(TestBackend::new(10, 5));
        backend.set_cursor_position((3, 4)).unwrap();
        assert_eq!(backend.get_cursor_position().unwrap(), Position::new(3, 4));
        assert_eq!(backend.size().unwrap(), Size::new(10, 5));
    }

    struct FlushCounter(Rc<Counter<usize>>);

    impl Write for FlushCounter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    #[test]
    fn flushing_reaches_the_terminal() {
        let flushes = Rc::new(Counter::new(0));
        let mut backend = HyperlinkBackend::new(CrosstermBackend::new(FlushCounter(flushes.clone())));
        Backend::flush(&mut backend).unwrap();
        assert_eq!(flushes.get(), 1);
    }
}
