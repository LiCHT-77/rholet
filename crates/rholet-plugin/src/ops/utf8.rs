use std::mem;

#[derive(Default)]
pub struct Utf8Stream {
    carry: Vec<u8>,
}

impl Utf8Stream {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.carry.extend_from_slice(bytes);
        let tail = (1..=self.carry.len().min(3))
            .find(|n| {
                let lead = self.carry[self.carry.len() - n];
                let len = match lead {
                    0xC0..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF7 => 4,
                    _ => 0,
                };
                len > *n
            })
            .unwrap_or(0);
        let rest = self.carry.split_off(self.carry.len() - tail);
        let text = String::from_utf8_lossy(&self.carry).into_owned();
        self.carry = rest;
        text
    }

    pub fn finish(&mut self) -> String {
        String::from_utf8_lossy(&mem::take(&mut self.carry)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::Utf8Stream;

    #[test]
    fn a_character_split_across_chunks_survives() {
        let bytes = "aéあ😀b".as_bytes();
        let mut stream = Utf8Stream::default();
        let mut out: String = bytes.iter().map(|b| stream.push(&[*b])).collect();
        out.push_str(&stream.finish());
        assert_eq!(out, "aéあ😀b");
    }

    #[test]
    fn a_complete_character_at_the_end_of_a_chunk_is_not_held_back() {
        let mut stream = Utf8Stream::default();
        for text in ["é", "あ", "😀"] {
            assert_eq!(stream.push(text.as_bytes()), text);
        }
    }

    #[test]
    fn invalid_bytes_do_not_hold_back_later_text() {
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"\xffok"), "\u{fffd}ok");
        assert_eq!(stream.push(b"\xe3"), "");
        assert_eq!(stream.finish(), "\u{fffd}");
    }
}
