use super::super::{
    class_by_name, range_rank, AssertKind, CharSet, Class, Esc, Flavor, Node, PResult, E_BRACK,
    E_ECOLLATE, E_ECTYPE, E_ERANGE, E_ESCAPE,
};
use super::Parser;
use std::sync::Arc;

impl Parser {
    fn lexdigits(&mut self, base: u32, minlen: usize, maxlen: usize) -> PResult<u32> {
        let mut n: u32 = 0;
        let mut len = 0usize;
        while len < maxlen {
            let d = match self.peek().and_then(|c| c.to_digit(16)) {
                Some(d) if d < base => d,
                _ => break,
            };
            self.i += 1;
            n = n.saturating_mul(base).saturating_add(d);
            len += 1;
        }
        if len < minlen {
            return Err(E_ESCAPE);
        }
        Ok(n)
    }

    /// ARE backslash escape (the backslash is consumed; not at EOF).
    pub(super) fn lexescape(&mut self, in_bracket: bool) -> PResult<Esc> {
        let _ = in_bracket;
        let c = self.c[self.i];
        self.i += 1;
        if !c.is_ascii_alphanumeric() {
            return Ok(Esc::Ch(c));
        }
        Ok(match c {
            'a' => Esc::Ch('\x07'),
            'A' => Esc::Assert(AssertKind::StartStr),
            'b' => Esc::Ch('\x08'),
            'B' => Esc::Ch('\\'),
            'c' => {
                if self.eof() {
                    return Err(E_ESCAPE);
                }
                let x = self.c[self.i];
                self.i += 1;
                Esc::Ch(char::from_u32((x as u32) & 0o37).ok_or(E_ESCAPE)?)
            }
            'd' => Esc::Cls(Class::Digit, false),
            'D' => Esc::Cls(Class::Digit, true),
            'e' => Esc::Ch('\x1b'),
            'f' => Esc::Ch('\x0c'),
            'm' => Esc::Assert(AssertKind::WordStart),
            'M' => Esc::Assert(AssertKind::WordEnd),
            'n' => Esc::Ch('\n'),
            'r' => Esc::Ch('\r'),
            's' => Esc::Cls(Class::Space, false),
            'S' => Esc::Cls(Class::Space, true),
            't' => Esc::Ch('\t'),
            'u' => {
                let v = self.lexdigits(16, 4, 4)?;
                Esc::Ch(char::from_u32(v).ok_or(E_ESCAPE)?)
            }
            'U' => {
                let v = self.lexdigits(16, 8, 8)?;
                Esc::Ch(char::from_u32(v).ok_or(E_ESCAPE)?)
            }
            'v' => Esc::Ch('\x0b'),
            'w' => Esc::Cls(Class::Word, false),
            'W' => Esc::Cls(Class::Word, true),
            'x' => {
                let v = self.lexdigits(16, 1, 255)?;
                Esc::Ch(char::from_u32(v).ok_or(E_ESCAPE)?)
            }
            'y' => Esc::Assert(AssertKind::WordBoundary),
            'Y' => Esc::Assert(AssertKind::NotWordBoundary),
            'Z' => Esc::Assert(AssertKind::EndStr),
            '1'..='9' | '0' => {
                let save = self.i; // just after the first digit
                if c != '0' {
                    let mut j = save - 1;
                    let mut val: u64 = 0;
                    let mut cnt = 0;
                    while cnt < 255 && j < self.c.len() && self.c[j].is_ascii_digit() {
                        val = (val * 10 + self.c[j] as u64 - '0' as u64).min(1 << 30);
                        j += 1;
                        cnt += 1;
                    }
                    if j == save || (val > 0 && (val as usize) <= self.nopen) {
                        self.i = j;
                        return Ok(Esc::Backref(val as usize));
                    }
                }
                // octal escape
                self.i = save - 1;
                let mut v: u32 = 0;
                let mut len = 0;
                while len < 3 {
                    match self.peek().and_then(|ch| ch.to_digit(8)) {
                        Some(d) => {
                            v = v * 8 + d;
                            self.i += 1;
                            len += 1;
                        }
                        None => break,
                    }
                }
                if len < 1 {
                    return Err(E_ESCAPE);
                }
                if v > 0xff {
                    self.i -= 1;
                    v >>= 3;
                }
                Esc::Ch(char::from_u32(v).ok_or(E_ESCAPE)?)
            }
            _ => return Err(E_ESCAPE),
        })
    }

    /// Read `[.x.]`, `[=x=]` or `[:x:]` content up to the closing `<delim>]`.
    fn bracket_item_text(&mut self, delim: char) -> PResult<String> {
        let mut s = String::new();
        loop {
            let c = self.peek().ok_or(E_BRACK)?;
            if c == delim && self.peek_at(1) == Some(']') {
                self.i += 2;
                return Ok(s);
            }
            self.i += 1;
            s.push(c);
        }
    }

    fn collating_element(name: &str, err: &'static str) -> PResult<char> {
        let mut it = name.chars();
        if let (Some(c), None) = (it.next(), it.clone().next()) {
            return Ok(c);
        }
        let c = match name {
            "NUL" => '\0',
            "tab" => '\t',
            "newline" => '\n',
            "vertical-tab" => '\x0b',
            "form-feed" => '\x0c',
            "carriage-return" => '\r',
            "space" => ' ',
            "exclamation-mark" => '!',
            "quotation-mark" => '"',
            "number-sign" => '#',
            "dollar-sign" => '$',
            "percent-sign" => '%',
            "ampersand" => '&',
            "apostrophe" => '\'',
            "left-parenthesis" => '(',
            "right-parenthesis" => ')',
            "asterisk" => '*',
            "plus-sign" => '+',
            "comma" => ',',
            "hyphen" | "hyphen-minus" => '-',
            "period" | "full-stop" => '.',
            "slash" | "solidus" => '/',
            "zero" => '0',
            "one" => '1',
            "two" => '2',
            "three" => '3',
            "four" => '4',
            "five" => '5',
            "six" => '6',
            "seven" => '7',
            "eight" => '8',
            "nine" => '9',
            "colon" => ':',
            "semicolon" => ';',
            "less-than-sign" => '<',
            "equals-sign" => '=',
            "greater-than-sign" => '>',
            "question-mark" => '?',
            "commercial-at" => '@',
            "left-square-bracket" => '[',
            "backslash" | "reverse-solidus" => '\\',
            "right-square-bracket" => ']',
            "circumflex" | "circumflex-accent" => '^',
            "underscore" | "low-line" => '_',
            "grave-accent" => '`',
            "left-brace" | "left-curly-bracket" => '{',
            "vertical-line" => '|',
            "right-brace" | "right-curly-bracket" => '}',
            "tilde" => '~',
            "DEL" => '\x7f',
            _ => return Err(err),
        };
        Ok(c)
    }

    /// Bracket expression; the opening `[` is already consumed.
    pub(super) fn parse_bracket(&mut self) -> PResult<Node> {
        let neg = if self.peek() == Some('^') {
            self.i += 1;
            true
        } else {
            false
        };
        let mut set = CharSet { neg, ranges: Vec::new(), classes: Vec::new(), byte_order: self.byte_order };
        let mut first = true;
        loop {
            let c = self.peek().ok_or(E_BRACK)?;
            self.i += 1;
            if c == ']' && !first {
                break;
            }
            let was_first = first;
            first = false;
            // Start element of a (possible) range.
            let start: char;
            match c {
                '[' => match self.peek() {
                    None => return Err(E_BRACK),
                    Some('.') => {
                        self.i += 1;
                        let name = self.bracket_item_text('.')?;
                        if name.is_empty() {
                            return Err(E_ECOLLATE);
                        }
                        start = Self::collating_element(&name, E_ECOLLATE)?;
                    }
                    Some('=') => {
                        self.i += 1;
                        let name = self.bracket_item_text('=')?;
                        if name.is_empty() {
                            return Err(E_ECOLLATE);
                        }
                        let ch = Self::collating_element(&name, E_ECOLLATE)?;
                        set.ranges.push((ch, ch));
                        continue;
                    }
                    Some(':') => {
                        self.i += 1;
                        let name = self.bracket_item_text(':')?;
                        if name.is_empty() {
                            return Err(E_ECTYPE);
                        }
                        let cl = class_by_name(&name).ok_or(E_ECTYPE)?;
                        set.classes.push((cl, false));
                        continue;
                    }
                    Some(_) => start = '[',
                },
                '\\' if self.flavor == Flavor::Are => {
                    if self.eof() {
                        return Err(E_ESCAPE);
                    }
                    match self.lexescape(true)? {
                        Esc::Ch(ch) => start = ch,
                        Esc::Cls(cl, n) => {
                            set.classes.push((cl, n));
                            continue;
                        }
                        _ => return Err(E_ESCAPE),
                    }
                }
                '-' => {
                    if was_first || self.peek() == Some(']') {
                        start = '-';
                    } else {
                        return Err(E_ERANGE);
                    }
                }
                other => start = other,
            }
            // Range?
            if self.peek() == Some('-') && self.peek_at(1) != Some(']') && self.peek_at(1).is_some() {
                self.i += 1;
                let c3 = self.peek().ok_or(E_BRACK)?;
                self.i += 1;
                let end: char = match c3 {
                    '[' => match self.peek() {
                        None => return Err(E_BRACK),
                        Some('.') => {
                            self.i += 1;
                            let name = self.bracket_item_text('.')?;
                            if name.is_empty() {
                                return Err(E_ECOLLATE);
                            }
                            Self::collating_element(&name, E_ECOLLATE)?
                        }
                        Some('=') | Some(':') => return Err(E_ERANGE),
                        Some(_) => '[',
                    },
                    '\\' if self.flavor == Flavor::Are => {
                        if self.eof() {
                            return Err(E_ESCAPE);
                        }
                        match self.lexescape(true)? {
                            Esc::Ch(ch) => ch,
                            Esc::Cls(..) => return Err(E_ERANGE),
                            _ => return Err(E_ESCAPE),
                        }
                    }
                    other => other,
                };
                if range_rank(start, self.byte_order) > range_rank(end, self.byte_order) {
                    return Err(E_ERANGE);
                }
                set.ranges.push((start, end));
            } else {
                set.ranges.push((start, start));
            }
        }
        Ok(Node::Set(Arc::new(set)))
    }
}
