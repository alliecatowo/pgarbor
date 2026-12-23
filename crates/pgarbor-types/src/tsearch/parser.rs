//! The `default` text search parser: splits text into typed tokens the way PostgreSQL's does.

use std::cell::Cell;

use crate::tslex::parser::{is_alpha, is_mark, is_url_char};

pub const ASCIIWORD: u8 = 1;
pub const WORD: u8 = 2;
pub const NUMWORD: u8 = 3;
pub const EMAIL: u8 = 4;
pub const URL: u8 = 5;
pub const HOST: u8 = 6;
pub const SFLOAT: u8 = 7;
pub const VERSION: u8 = 8;
pub const HWORD_NUMPART: u8 = 9;
pub const HWORD_PART: u8 = 10;
pub const HWORD_ASCIIPART: u8 = 11;
pub const BLANK: u8 = 12;
pub const TAG: u8 = 13;
pub const PROTOCOL: u8 = 14;
pub const NUMHWORD: u8 = 15;
pub const ASCIIHWORD: u8 = 16;
pub const HWORD: u8 = 17;
pub const URL_PATH: u8 = 18;
pub const FILE: u8 = 19;
pub const FLOAT: u8 = 20;
pub const INT: u8 = 21;
pub const UINT: u8 = 22;
pub const ENTITY: u8 = 23;

/// `ts_token_type('default')`: alias and description of token ids 1..=23.
pub const TOKEN_TYPES: [(&str, &str); 23] = [
    ("asciiword", "Word, all ASCII"),
    ("word", "Word, all letters"),
    ("numword", "Word, letters and digits"),
    ("email", "Email address"),
    ("url", "URL"),
    ("host", "Host"),
    ("sfloat", "Scientific notation"),
    ("version", "Version number"),
    ("hword_numpart", "Hyphenated word part, letters and digits"),
    ("hword_part", "Hyphenated word part, all letters"),
    ("hword_asciipart", "Hyphenated word part, all ASCII"),
    ("blank", "Space symbols"),
    ("tag", "XML tag"),
    ("protocol", "Protocol head"),
    ("numhword", "Hyphenated word, letters and digits"),
    ("asciihword", "Hyphenated word, all ASCII"),
    ("hword", "Hyphenated word, all letters"),
    ("url_path", "URL path"),
    ("file", "File or path name"),
    ("float", "Decimal notation"),
    ("int", "Signed integer"),
    ("uint", "Unsigned integer"),
    ("entity", "XML entity"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: u8,
    pub text: &'a str,
}

/// Digits other than ASCII ones count as letters here: they join words but do not make a word a
/// `numword`.
fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

fn is_word_start(c: char) -> bool {
    c.is_ascii_digit() || is_alpha(c)
}

fn is_word_char(c: char) -> bool {
    is_word_start(c) || is_mark(c)
}

/// Byte-level lookahead over the input. All multi-character token forms are ASCII.
///
/// A chain of words that is rejected as an email address or host is consumed one word at a time, so
/// the scans of such chains are remembered: every later word of a chain ends where the first did.
struct Text<'a> {
    input: &'a str,
    /// The start and end of the last local part scanned.
    local_part: Cell<(usize, usize)>,
    /// The last domain scanned at a token, and the last one scanned after an `@`.
    token_domain: Cell<Domain>,
    email_domain: Cell<Domain>,
    /// Set once a `<!--` has found no `-->`: then no later one can.
    unclosed_comment: Cell<bool>,
}

/// One scan over dot-separated labels.
#[derive(Clone, Copy, Default)]
struct Domain {
    from: usize,
    to: usize,
    /// The start and end of the last label that begins with a top-level domain.
    top: Option<(usize, usize)>,
}

impl<'a> Text<'a> {
    fn new(input: &'a str) -> Self {
        Text {
            input,
            local_part: Cell::default(),
            token_domain: Cell::default(),
            email_domain: Cell::default(),
            unclosed_comment: Cell::default(),
        }
    }
    fn at(&self, i: usize) -> u8 {
        self.input.as_bytes().get(i).copied().unwrap_or(0)
    }
    fn char_at(&self, i: usize) -> Option<char> {
        self.input.get(i..).and_then(|s| s.chars().next())
    }
    fn run(&self, mut i: usize, f: impl Fn(u8) -> bool) -> usize {
        while i < self.input.len() && f(self.at(i)) {
            i += 1;
        }
        i
    }
    fn digits(&self, i: usize) -> usize {
        self.run(i, |c| c.is_ascii_digit())
    }
    fn alnum(&self, i: usize) -> usize {
        self.run(i, |c| c.is_ascii_alphanumeric())
    }
    /// The end of the word at `i`, or `i` when none starts there.
    fn word_end(&self, mut i: usize) -> usize {
        if !self.char_at(i).is_some_and(is_word_start) {
            return i;
        }
        while let Some(c) = self.char_at(i).filter(|c| is_word_char(*c)) {
            i += c.len_utf8();
        }
        i
    }

    /// `[A-Za-z0-9]+([<sep>][A-Za-z0-9]+)*`, or `i` when there is none.
    fn joined(&self, i: usize, sep: &[u8]) -> usize {
        let mut end = self.alnum(i);
        while end > i && sep.contains(&self.at(end)) && self.at(end + 1).is_ascii_alphanumeric() {
            end = self.alnum(end + 1);
        }
        end
    }

    /// Dot-separated labels ending in a top-level domain of two or more letters.
    fn domain(&self, i: usize, last: &Cell<Domain>) -> Option<usize> {
        if !self.at(i).is_ascii_alphanumeric() {
            return None;
        }
        let mut scan = last.get();
        if !(scan.from..scan.to).contains(&i) {
            scan = self.scan_domain(i);
            last.set(scan);
        }
        // A top-level domain has to follow a dot, so it starts after `i`.
        scan.top.filter(|&(start, _)| start > i).map(|(_, end)| end)
    }

    fn scan_domain(&self, from: usize) -> Domain {
        let mut to = self.joined(from, b"-_");
        let mut top = None;
        while self.at(to) == b'.' && self.at(to + 1).is_ascii_alphanumeric() {
            let start = to + 1;
            let letters = self.run(start, |c| c.is_ascii_alphabetic());
            if letters - start >= 2 && !self.at(letters).is_ascii_digit() {
                top = Some((start, letters));
            }
            to = self.joined(start, b"-_");
        }
        Domain { from, to, top }
    }

    /// A domain with an optional port.
    fn host(&self, i: usize, last: &Cell<Domain>) -> Option<usize> {
        let end = self.domain(i, last)?;
        if self.at(end) == b':' && self.at(end + 1).is_ascii_digit() {
            return Some(self.digits(end + 1));
        }
        Some(end)
    }

    /// An email address starting with the letter or digit at `i`.
    fn email(&self, i: usize) -> Option<usize> {
        let (from, mut at) = self.local_part.get();
        if !(from..at).contains(&i) {
            at = self.joined(i, b"._-");
            self.local_part.set((i, at));
        }
        if self.at(at) != b'@' {
            return None;
        }
        self.host(at + 1, &self.email_domain)
    }

    /// End of the URL path that starts at `i`, if there is one.
    fn url_path(&self, i: usize) -> Option<usize> {
        let part = |c: u8| is_url_char(char::from(c));
        (self.at(i) == b'/' && part(self.at(i + 1))).then(|| self.run(i + 1, part))
    }

    fn protocol(&self, i: usize) -> Option<usize> {
        let end = self.run(i, |c| c.is_ascii_alphabetic());
        (end > i && self.input.get(end..).is_some_and(|s| s.starts_with("://"))).then_some(end + 3)
    }

    /// The rest of a file or path name, from a position inside it.
    fn path_tail(&self, mut i: usize) -> usize {
        let segment = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        loop {
            let (c, next) = (self.at(i), self.at(i + 1));
            if segment(c) || c == b'-' {
                i += 1;
            } else if c == b'/' && (segment(next) || next == b'.' || next == b'~') {
                i += 1;
                if next == b'~' {
                    i += 1;
                } else if next == b'.' {
                    i += if self.at(i + 1) == b'.' { 2 } else { 1 };
                }
            } else if c == b'.' && segment(next) {
                i += 1;
            } else {
                return i;
            }
        }
    }

    /// A file or path name starting at `i`.
    fn file(&self, i: usize) -> Option<usize> {
        let segment = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        let next = self.at(i + 1);
        match self.at(i) {
            b'/' => {
                if segment(next) {
                    Some(self.path_tail(i + 1))
                } else if next == b'.' && self.at(i + 2) == b'.' {
                    Some(self.path_tail(i + 3))
                } else if next == b'.' && segment(self.at(i + 2)) {
                    Some(self.path_tail(i + 2))
                } else {
                    None
                }
            }
            b'~' if next == b'/' => self.file(i + 1),
            b'~' => segment(next).then(|| self.path_tail(i + 1)),
            b'.' if next == b'/' => self.file(i + 1),
            // `..` is a path only when it stands alone or is followed by a slash.
            b'.' if next == b'.' => {
                let after = self.at(i + 2);
                (after == 0 || after == b'/' || after.is_ascii_whitespace()).then(|| self.path_tail(i + 2))
            }
            c if c.is_ascii_alphanumeric() => {
                let end = self.alnum(i);
                let (c, next) = (self.at(end), self.at(end + 1));
                let joins = (c == b'/' && (segment(next) || next == b'.' || next == b'~'))
                    || (c == b'.' && segment(next));
                joins.then(|| self.path_tail(end))
            }
            _ => None,
        }
    }

    /// A number starting with a digit: version, scientific or decimal notation.
    fn number(&self, i: usize) -> Option<(u8, usize)> {
        let int_end = self.digits(i);
        if int_end == i {
            return None;
        }
        let mut end = int_end;
        let mut groups = 1;
        while self.at(end) == b'.' && self.at(end + 1).is_ascii_digit() {
            end = self.digits(end + 1);
            groups += 1;
        }
        if groups > 2 {
            return Some((VERSION, end));
        }
        if matches!(self.at(end), b'e' | b'E') {
            let sign = usize::from(matches!(self.at(end + 1), b'+' | b'-'));
            if self.at(end + 1 + sign).is_ascii_digit() {
                return Some((SFLOAT, self.digits(end + 1 + sign)));
            }
        }
        Some((if groups == 2 { FLOAT } else { UINT }, end))
    }

    /// Whether the text at `i` turns ignoring on (`<script`, `<style`) or off (their end tags).
    /// As in PostgreSQL the name alone decides, followed by `>` or a space, even if the tag is
    /// never closed.
    fn script_or_style(&self, i: usize) -> Option<bool> {
        let rest = self.input.get(i..)?.strip_prefix('<')?;
        let (on, rest) = match rest.strip_prefix('/') {
            Some(rest) => (false, rest),
            None => (true, rest),
        };
        ["script", "style"].iter().find_map(|name| {
            let (head, tail) = rest.as_bytes().split_at_checked(name.len())?;
            let ends = tail.first().is_some_and(|&c| c == b'>' || c.is_ascii_whitespace());
            (ends && head.eq_ignore_ascii_case(name.as_bytes())).then_some(on)
        })
    }

    fn tag(&self, i: usize) -> Option<usize> {
        let rest = self.input.get(i..)?;
        if rest.starts_with("<!--") {
            if self.unclosed_comment.get() {
                return None;
            }
            let end = rest[4..].find("-->").map(|n| i + 4 + n + 3);
            self.unclosed_comment.set(end.is_none());
            return end;
        }
        let mut j = i + 1;
        if matches!(self.at(j), b'/' | b'!' | b'?') {
            j += 1;
        }
        if !self.at(j).is_ascii_alphabetic() {
            return None;
        }
        j = self.run(j, |c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'-' | b'_'));
        match self.at(j) {
            b'>' => return Some(j + 1),
            b'/' if self.at(j + 1) == b'>' => return Some(j + 2),
            c if !c.is_ascii_whitespace() => return None,
            _ => {}
        }
        let mut quote = 0;
        while j < self.input.len() {
            let c = self.at(j);
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else if c == b'>' {
                return Some(j + 1);
            } else if c == b'<' {
                return None;
            } else if c == b'"' || c == b'\'' {
                quote = c;
            }
            j += 1;
        }
        None
    }

    fn entity(&self, i: usize) -> Option<usize> {
        let mut j = i + 1;
        let end = if self.at(j) == b'#' {
            j += 1;
            if matches!(self.at(j), b'x' | b'X') {
                j += 1;
                let end = self.run(j, |c| c.is_ascii_hexdigit());
                (end > j).then_some(end)?
            } else {
                let end = self.digits(j);
                (end > j).then_some(end)?
            }
        } else if self.at(j).is_ascii_alphabetic() {
            self.alnum(j)
        } else {
            return None;
        };
        (self.at(end) == b';').then_some(end + 1)
    }

    fn word_kind(&self, start: usize, end: usize, ascii: u8, letters: u8, numeric: u8) -> u8 {
        let word = &self.input[start..end];
        if word.chars().any(is_digit) {
            numeric
        } else if word.is_ascii() {
            ascii
        } else {
            letters
        }
    }
}

/// [`parse`] in a database with `encoding`. The libc locale of a single-byte database is `C`, in which only
/// ASCII characters are letters.
pub fn parse_in(encoding: i32, input: &str) -> Vec<Token<'_>> {
    if input.is_ascii() || encoding == crate::text::encoding::UTF8 {
        return parse(input);
    }
    // Blanks of the same length keep the offsets.
    let blank = |c: char| match c.len_utf8() {
        1 => c,
        2 => '\u{a0}',
        3 => '\u{2003}',
        _ => '\u{f0000}',
    };
    let masked: String = input.chars().map(blank).collect();
    let offset = |token: &Token| token.text.as_ptr() as usize - masked.as_ptr() as usize;
    let tokens = parse(&masked);
    let own = |t: &Token| Some(Token { kind: t.kind, text: input.get(offset(t)..offset(t) + t.text.len())? });
    tokens.iter().filter_map(own).collect()
}

/// Split `input` into tokens. Hyphenated words and URLs yield the whole followed by their parts.
pub fn parse(input: &str) -> Vec<Token<'_>> {
    let t = Text::new(input);
    let mut out = Vec::new();
    let mut i = 0;
    let mut ignore = false;
    while i < input.len() {
        if let Some(on) = t.script_or_style(i) {
            ignore = on;
        }
        i = match ignore {
            true => ignored(&t, input, i, &mut out),
            false => token(&t, input, i, &mut out),
        };
    }
    out
}

/// Append the token at `i` inside a script or style element, where only tags and comments are
/// recognized and everything else up to the next `<` is blank.
fn ignored<'a>(t: &Text<'_>, input: &'a str, i: usize, out: &mut Vec<Token<'a>>) -> usize {
    let tag = if t.at(i) == b'<' { t.tag(i) } else { None };
    let (kind, end) = match tag {
        Some(end) => (TAG, end),
        None => (BLANK, input[i..].char_indices().skip(1).find(|&(_, c)| c == '<').map_or(input.len(), |(n, _)| i + n)),
    };
    out.push(Token { kind, text: &input[i..end] });
    end
}

/// Append the token (or compound of tokens) at `i` and return the position after it.
fn token<'a>(t: &Text<'_>, input: &'a str, i: usize, out: &mut Vec<Token<'a>>) -> usize {
    let mut emit = |kind: u8, from: usize, to: usize| out.push(Token { kind, text: &input[from..to] });
    let c = t.at(i);
    if c.is_ascii_alphanumeric() {
        if let Some(end) = t.email(i) {
            emit(EMAIL, i, end);
            return end;
        }
        if let Some(end) = t.host(i, &t.token_domain) {
            if let Some(path) = t.url_path(end) {
                emit(URL, i, path);
                emit(HOST, i, end);
                emit(URL_PATH, end, path);
                return path;
            }
            emit(HOST, i, end);
            return end;
        }
        if let Some(end) = t.protocol(i) {
            emit(PROTOCOL, i, end);
            return end;
        }
    }
    if c.is_ascii_digit() {
        let run = t.alnum(i);
        if t.at(run) == b'/' {
            if let Some(end) = t.file(i) {
                emit(FILE, i, end);
                return end;
            }
        }
        if let Some((kind, end)) = t.number(i) {
            // Digits running into letters form a word unless they already read as a number.
            if kind != UINT || !t.char_at(end).is_some_and(is_word_char) {
                emit(kind, i, end);
                return end;
            }
        }
    }
    if let Some(end) = t.file(i) {
        emit(FILE, i, end);
        return end;
    }
    let Some(first) = t.char_at(i) else { return input.len() };
    if is_word_start(first) {
        let end = t.word_end(i);
        let has_letter = |from: usize, to: usize| input[from..to].chars().any(|c| !is_digit(c));
        let mut parts = vec![(i, end)];
        let mut last = end;
        // Checked once: rescanning a long first part for every later part would be quadratic.
        let hyphenable = has_letter(i, end);
        while hyphenable && t.at(last) == b'-' {
            let next = t.word_end(last + 1);
            if next == last + 1 || !has_letter(last + 1, next) {
                break;
            }
            parts.push((last + 1, next));
            last = next;
        }
        if parts.len() == 1 {
            emit(t.word_kind(i, end, ASCIIWORD, WORD, NUMWORD), i, end);
            return end;
        }
        emit(t.word_kind(i, last, ASCIIHWORD, HWORD, NUMHWORD), i, last);
        for (n, (from, to)) in parts.iter().copied().enumerate() {
            if n > 0 {
                emit(BLANK, from - 1, from);
            }
            emit(t.word_kind(from, to, HWORD_ASCIIPART, HWORD_PART, HWORD_NUMPART), from, to);
        }
        // A following "-123" is punctuation and a number, not a signed number.
        if t.at(last) == b'-' && t.at(last + 1).is_ascii_digit() {
            emit(BLANK, last, last + 1);
            return last + 1;
        }
        return last;
    }
    if c == b'<' {
        if let Some(end) = t.tag(i) {
            emit(TAG, i, end);
            return end;
        }
    }
    if c == b'&' {
        if let Some(end) = t.entity(i) {
            emit(ENTITY, i, end);
            return end;
        }
    }
    if matches!(c, b'+' | b'-') {
        if let Some((kind, end)) = t.number(i + 1) {
            if kind != VERSION {
                emit(if kind == UINT { INT } else { kind }, i, end);
                return end;
            }
        }
    }
    // A run of everything that cannot start another token.
    let mut end = i + first.len_utf8();
    while let Some(c) = t.char_at(end) {
        if is_word_start(c) || matches!(c, '<' | '-' | '+' | '&' | '/') {
            break;
        }
        end += c.len_utf8();
    }
    emit(BLANK, i, end);
    end
}
