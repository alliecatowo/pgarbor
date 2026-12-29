//! Source text map: converts sqlparser `Location { line, column }` (1-based, counted in
//! characters; a `\n` starts a new line) into PostgreSQL error positions (1-based CHARACTER offsets
//! into the whole query string, `ErrorResponse` field `P`) and into byte offsets for slicing.
//! Fully implemented, frozen (v1).
//!
//! One `SourceMap` is built per submitted query string (which may contain several statements):
//! PG reports positions relative to the full string, so a statement in the middle of a script
//! carries a position that includes everything before it.
use pgarbor_types::text::encoding::UTF8;
use sqlparser::tokenizer::{Location, Span};

/// Line index of a query string.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SourceMap {
    text: String,
    /// For each line: (character index of its first char, byte index of its first char).
    lines: Vec<(usize, usize)>,
    encoding: i32,
    /// Byte offset of every [`MARK`]th character: a position is found by scanning from the closest one.
    marks: Vec<usize>,
    /// Characters in the text.
    chars: usize,
    /// Every byte is ASCII (1 byte per char), so byte and char offsets are identical.
    ascii: bool,
}

const MARK: usize = 64;

impl SourceMap {
    pub fn new(text: &str) -> SourceMap {
        let mut lines = vec![(0usize, 0usize)];
        if text.is_ascii() {
            let bytes = text.as_bytes();
            let mut off = 0usize;
            while let Some(rel) = bytes[off..].iter().position(|&b| b == b'\n') {
                let next = off + rel + 1;
                lines.push((next, next));
                off = next;
            }
            return SourceMap { text: text.to_string(), lines, encoding: UTF8, marks: Vec::new(), chars: bytes.len(), ascii: true };
        }
        let mut marks = Vec::with_capacity(text.len() / MARK + 1);
        let mut chars = 0usize;
        for (byte, ch) in text.char_indices() {
            if chars.is_multiple_of(MARK) {
                marks.push(byte);
            }
            chars += 1;
            if ch == '\n' {
                lines.push((chars, byte + ch.len_utf8()));
            }
        }
        SourceMap { text: text.to_string(), lines, encoding: UTF8, marks, chars, ascii: false }
    }

    /// The text belongs to a database with the encoding `encoding` (`pg_enc` number).
    pub fn with_encoding(self, encoding: i32) -> SourceMap {
        SourceMap { encoding, ..self }
    }

    pub fn encoding(&self) -> i32 {
        self.encoding
    }

    /// The full query text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// PG error position (1-based character offset) of a location; `None` for the empty
    /// location (`line == 0`) or a line past the end.
    pub fn char_pos(&self, loc: Location) -> Option<u32> {
        if loc.line == 0 || loc.column == 0 {
            return None;
        }
        let (char_start, _) = *self.lines.get(loc.line as usize - 1)?;
        Some((char_start as u64 + loc.column) as u32)
    }

    /// Position of the start of a span.
    pub fn pos_of_span(&self, span: Span) -> Option<u32> {
        self.char_pos(span.start)
    }

    /// Byte offset of a location (clamped to the text length), `None` for the empty location.
    pub fn byte_offset(&self, loc: Location) -> Option<usize> {
        if loc.line == 0 || loc.column == 0 {
            return None;
        }
        let line = loc.line as usize - 1;
        let (char_start, _) = *self.lines.get(line)?;
        // A column past the end of the line is the line break, or the end of the text.
        let line_end = self.lines.get(line + 1).map_or(self.chars, |(next, _)| next - 1);
        let at = char_start.saturating_add(loc.column as usize - 1).min(line_end);
        if self.ascii {
            return Some(at);
        }
        let mark = self.marks.get(at / MARK).copied().unwrap_or(self.text.len());
        Some(self.text[mark..].char_indices().nth(at % MARK).map_or(self.text.len(), |(off, _)| mark + off))
    }

    /// Position one past the last character (for `syntax error at end of input`).
    pub fn end_pos(&self) -> u32 {
        (self.chars + 1) as u32
    }

    /// Convert a byte offset into a 1-based character position.
    pub fn pos_of_byte(&self, byte: usize) -> u32 {
        let byte = byte.min(self.text.len());
        if self.ascii {
            return (byte + 1) as u32;
        }
        // Characters that start before `byte`: whole marks, then the rest one by one.
        let mark = self.marks.partition_point(|m| *m < byte).saturating_sub(1);
        let start = self.marks.get(mark).copied().unwrap_or(0);
        let rest = self.text[start..].char_indices().take_while(|(off, _)| start + off < byte).count();
        (mark * MARK + rest + 1) as u32
    }

    /// Slice by byte offsets (clamped, char-boundary safe).
    pub fn slice(&self, start: usize, end: usize) -> &str {
        let mut s = start.min(self.text.len());
        let mut e = end.min(self.text.len());
        while s > 0 && !self.text.is_char_boundary(s) {
            s -= 1;
        }
        while e < self.text.len() && !self.text.is_char_boundary(e) {
            e += 1;
        }
        &self.text[s..e.max(s)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(line: u64, column: u64) -> Location {
        Location { line, column }
    }

    #[test]
    fn positions_across_lines() {
        let m = SourceMap::new("select 1;\nselect é, 2");
        assert_eq!(m.char_pos(loc(1, 1)), Some(1));
        assert_eq!(m.char_pos(loc(2, 1)), Some(11));
        // 'é' is one character but two bytes.
        assert_eq!(m.char_pos(loc(2, 10)), Some(20));
        assert_eq!(m.byte_offset(loc(2, 9)), Some(10 + 7 + 2));
        assert_eq!(m.char_pos(loc(0, 0)), None);
        assert_eq!(m.end_pos(), 22);
    }

    #[test]
    fn positions_match_a_scan_of_the_text() {
        let line = "sélect 'a', ".repeat(30);
        for text in [String::new(), "x".repeat(64), format!("{line}\n\n{line}é\n"), "é".repeat(200)] {
            let m = SourceMap::new(&text);
            assert_eq!(m.end_pos() as usize, text.chars().count() + 1);
            for byte in (0..=text.len()).filter(|b| text.is_char_boundary(*b)) {
                assert_eq!(m.pos_of_byte(byte) as usize, text[..byte].chars().count() + 1, "byte {byte}");
            }
            let mut start = 0;
            for (n, l) in text.split('\n').enumerate() {
                for column in 1..=l.chars().count() + 3 {
                    let expected = l.char_indices().nth(column - 1).map_or(l.len(), |(off, _)| off);
                    assert_eq!(m.byte_offset(loc(n as u64 + 1, column as u64)), Some(start + expected), "{n}:{column}");
                }
                start += l.len() + 1;
            }
        }
    }

    #[test]
    fn slice_is_boundary_safe() {
        let m = SourceMap::new("aé;");
        assert_eq!(m.slice(0, 2), "aé");
    }

    #[test]
    fn ascii_fast_path_matches_full_scan() {
        let cases = [
            ("", true),
            ("SELECT 1", true),
            ("INSERT INTO t (id, val) VALUES (1,'a'),(2,'b')", true),
            ("SELECT 1;\nSELECT 2;\n\nSELECT 3\n", true),
            ("a\nb\nc", true),
            ("select 1;\nselect é, 2;\nselect '🚀'", false),
        ];
        for (text, expect_ascii) in cases {
            let m = SourceMap::new(text);
            assert_eq!(m.ascii, expect_ascii, "ascii flag for {text:?}");
            assert_eq!(m.marks.is_empty(), expect_ascii, "marks empty for {text:?}");
            assert_eq!(m.end_pos() as usize, text.chars().count() + 1, "end_pos for {text:?}");
            assert_eq!(m.char_pos(loc(0, 1)), None);
            assert_eq!(m.char_pos(loc(1, 0)), None);
            assert_eq!(m.byte_offset(loc(0, 1)), None);
            assert_eq!(m.byte_offset(loc(1, 0)), None);

            // Build the reference UTF-8 SourceMap unconditionally to prove exact parity.
            let mut ref_lines = vec![(0usize, 0usize)];
            let mut ref_marks = Vec::with_capacity(text.len() / MARK + 1);
            let mut ref_chars = 0usize;
            for (byte, ch) in text.char_indices() {
                if ref_chars % MARK == 0 {
                    ref_marks.push(byte);
                }
                ref_chars += 1;
                if ch == '\n' {
                    ref_lines.push((ref_chars, byte + ch.len_utf8()));
                }
            }
            let reference = SourceMap {
                text: text.to_string(),
                lines: ref_lines,
                encoding: UTF8,
                marks: ref_marks,
                chars: ref_chars,
                ascii: false,
            };

            assert_eq!(m.end_pos(), reference.end_pos());
            for byte in 0..=text.len() + 2 {
                assert_eq!(m.pos_of_byte(byte), reference.pos_of_byte(byte), "pos_of_byte({byte}) for {text:?}");
            }
            for line in 1..=reference.lines.len() as u64 + 1 {
                for col in 1..=text.len() as u64 + 3 {
                    let l = loc(line, col);
                    assert_eq!(m.char_pos(l), reference.char_pos(l), "char_pos({l:?}) for {text:?}");
                    assert_eq!(m.byte_offset(l), reference.byte_offset(l), "byte_offset({l:?}) for {text:?}");
                }
            }
            for start in 0..=text.len() + 1 {
                for end in start..=text.len() + 1 {
                    assert_eq!(m.slice(start, end), reference.slice(start, end), "slice({start},{end}) for {text:?}");
                }
            }
        }
    }
}
