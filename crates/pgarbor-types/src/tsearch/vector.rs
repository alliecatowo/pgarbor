//! `tsvector`: a sorted set of lexemes, each with optional weighted word positions.
use super::{syntax_error, too_long, weight_letter};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

/// Largest position stored; larger values are clamped to it.
pub const MAX_POSITION: u16 = (1 << 14) - 1;
/// Positions kept per lexeme.
pub const MAX_POSITIONS: usize = 256;
/// Largest lexeme in bytes.
pub const MAX_LEXEME: usize = (1 << 11) - 1;
/// Largest total of lexeme bytes and position data in one vector.
const MAX_VECTOR_BYTES: usize = (1 << 20) - 1;

/// A position is `weight << 14 | position`; weight 3 is `A` and 0 is `D`.
pub fn pos_of(entry: u16) -> u16 {
    entry & MAX_POSITION
}
pub fn weight_of(entry: u16) -> u16 {
    entry >> 14
}
pub fn entry(position: u16, weight: u16) -> u16 {
    (weight << 14) | (position & MAX_POSITION)
}
/// Clamp a word position to the largest one a vector can hold.
pub fn clamp_position(position: u64) -> u16 {
    position.min(u64::from(MAX_POSITION)) as u16
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lexeme {
    pub word: String,
    /// Sorted by position; empty when the lexeme carries no positions.
    pub positions: Vec<u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsVector {
    /// Strictly ascending by word bytes.
    lexemes: Vec<Lexeme>,
}

/// Sort by position, keep the heaviest weight of a repeated position and cap the list.
pub fn unique_positions(positions: &mut Vec<u16>) {
    positions.sort_by_key(|p| pos_of(*p));
    let mut out: Vec<u16> = Vec::with_capacity(positions.len().min(MAX_POSITIONS));
    for &p in positions.iter() {
        match out.last_mut() {
            Some(last) if pos_of(*last) == pos_of(p) => {
                if weight_of(p) > weight_of(*last) {
                    *last = p;
                }
            }
            _ => {
                if out.len() >= MAX_POSITIONS || out.last().is_some_and(|l| pos_of(*l) == MAX_POSITION) {
                    break;
                }
                out.push(p);
            }
        }
    }
    *positions = out;
}

impl TsVector {
    /// Sort lexemes, merge duplicates and enforce the size limits.
    pub fn from_lexemes(mut lexemes: Vec<Lexeme>) -> Result<TsVector> {
        lexemes.sort_by(|a, b| a.word.cmp(&b.word));
        let mut out: Vec<Lexeme> = Vec::with_capacity(lexemes.len());
        for mut l in lexemes {
            super::check_no_nul(&l.word)?;
            if l.positions.iter().any(|p| pos_of(*p) == 0) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "wrong position info in tsvector"));
            }
            match out.last_mut() {
                Some(last) if last.word == l.word => last.positions.append(&mut l.positions),
                _ => out.push(l),
            }
        }
        let mut bytes = 0usize;
        for l in &mut out {
            if l.word.len() > MAX_LEXEME {
                return Err(too_long(format!(
                    "word is too long ({} bytes, max {MAX_LEXEME} bytes)",
                    l.word.len()
                )));
            }
            unique_positions(&mut l.positions);
            bytes += l.word.len();
            if !l.positions.is_empty() {
                bytes += (bytes & 1) + 2 + 2 * l.positions.len();
            }
        }
        if bytes > MAX_VECTOR_BYTES {
            return Err(too_long(format!(
                "string is too long for tsvector ({bytes} bytes, max {MAX_VECTOR_BYTES} bytes)"
            )));
        }
        Ok(TsVector { lexemes: out })
    }

    #[cfg(test)]
    pub(crate) fn from_raw_for_test(lexemes: Vec<Lexeme>) -> TsVector {
        TsVector { lexemes }
    }

    pub fn lexemes(&self) -> &[Lexeme] {
        &self.lexemes
    }
    pub fn len(&self) -> usize {
        self.lexemes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.lexemes.is_empty()
    }

    pub fn find(&self, word: &str) -> Option<&Lexeme> {
        self.lexemes
            .binary_search_by(|l| l.word.as_str().cmp(word))
            .ok()
            .map(|i| &self.lexemes[i])
    }

    /// Lexemes equal to `word`, or starting with it when `prefix` is set.
    pub fn matching(&self, word: &str, prefix: bool) -> &[Lexeme] {
        let start = self.lexemes.partition_point(|l| l.word.as_str() < word);
        let rest = &self.lexemes[start..];
        let n = if prefix {
            rest.iter().take_while(|l| l.word.starts_with(word)).count()
        } else {
            usize::from(rest.first().is_some_and(|l| l.word == word))
        };
        &rest[..n]
    }

    pub fn parse(input: &str) -> Result<TsVector> {
        let mut scan = Scanner { s: input, at: 0 };
        let mut lexemes = Vec::new();
        while let Some((word, positions)) = scan.next_lexeme(input)? {
            lexemes.push(Lexeme { word, positions });
        }
        TsVector::from_lexemes(lexemes)
    }

    pub fn output(&self) -> String {
        let mut out = String::new();
        for (i, l) in self.lexemes.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            super::push_quoted(&mut out, &l.word);
            for (j, p) in l.positions.iter().enumerate() {
                out.push(if j == 0 { ':' } else { ',' });
                out.push_str(&pos_of(*p).to_string());
                if weight_of(*p) != 0 {
                    out.push(weight_letter(weight_of(*p)));
                }
            }
        }
        out
    }

    pub fn send(&self) -> Vec<u8> {
        let mut out = (self.lexemes.len() as i32).to_be_bytes().to_vec();
        for l in &self.lexemes {
            out.extend_from_slice(l.word.as_bytes());
            out.push(0);
            out.extend_from_slice(&(l.positions.len() as u16).to_be_bytes());
            for p in &l.positions {
                out.extend_from_slice(&p.to_be_bytes());
            }
        }
        out
    }

    /// Decode the binary format; `None` for malformed data.
    pub fn recv(buf: &[u8]) -> Option<TsVector> {
        let mut r = super::Wire { buf };
        let n = u32::try_from(r.i32()?).ok()?;
        let mut lexemes = Vec::new();
        for _ in 0..n {
            let word = r.cstring()?;
            let npos = usize::from(r.u16()?);
            if npos > MAX_POSITIONS || word.len() > MAX_LEXEME {
                return None;
            }
            let mut positions = Vec::with_capacity(npos);
            for _ in 0..npos {
                let packed = r.u16()?;
                if pos_of(packed) == 0 {
                    return None;
                }
                positions.push(packed);
            }
            lexemes.push(Lexeme { word, positions });
        }
        if !r.buf.is_empty() {
            return None;
        }
        TsVector::from_lexemes(lexemes).ok()
    }

    /// Size of PostgreSQL's in-memory value, which its ordering compares first.
    fn pg_size(&self) -> usize {
        let mut data = 0usize;
        for l in &self.lexemes {
            data += l.word.len();
            if !l.positions.is_empty() {
                data += (data & 1) + 2 + 2 * l.positions.len();
            }
        }
        8 + 4 * self.lexemes.len() + data
    }

    /// PostgreSQL's `tsvector` btree order.
    pub fn pg_cmp(&self, other: &TsVector) -> Ordering {
        self.pg_size()
            .cmp(&other.pg_size())
            .then_with(|| self.len().cmp(&other.len()))
            .then_with(|| {
                for (a, b) in self.lexemes.iter().zip(&other.lexemes) {
                    // A lexeme with positions sorts before one without.
                    let ord = a
                        .positions
                        .is_empty()
                        .cmp(&b.positions.is_empty())
                        .then_with(|| a.word.cmp(&b.word))
                        .then_with(|| b.positions.len().cmp(&a.positions.len()))
                        .then_with(|| {
                            a.positions
                                .iter()
                                .zip(&b.positions)
                                .map(|(x, y)| {
                                    pos_of(*y).cmp(&pos_of(*x)).then(weight_of(*y).cmp(&weight_of(*x)))
                                })
                                .find(|o| o.is_ne())
                                .unwrap_or(Ordering::Equal)
                        });
                    if ord.is_ne() {
                        return ord;
                    }
                }
                Ordering::Equal
            })
    }

    /// Append bytes whose order and equality are those of [`TsVector::pg_cmp`].
    pub(crate) fn key_body(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.pg_size() as u64).to_be_bytes());
        out.extend_from_slice(&(self.len() as u64).to_be_bytes());
        for l in &self.lexemes {
            out.push(u8::from(l.positions.is_empty()));
            crate::keycodec::put_bytes(out, l.word.as_bytes());
            out.extend_from_slice(&(!(l.positions.len() as u64)).to_be_bytes());
            for &p in &l.positions {
                out.extend_from_slice(&(!pos_of(p)).to_be_bytes());
                out.extend_from_slice(&(!weight_of(p)).to_be_bytes());
            }
        }
    }

    pub fn strip(&self) -> TsVector {
        TsVector {
            lexemes: self.lexemes.iter().map(|l| Lexeme { word: l.word.clone(), positions: Vec::new() }).collect(),
        }
    }

    /// Set the weight of every position, or only of the lexemes named in `only`.
    pub fn set_weight(&self, weight: u16, only: Option<&[String]>) -> TsVector {
        let mut out = self.clone();
        for l in &mut out.lexemes {
            if only.is_none_or(|words| words.contains(&l.word)) {
                for p in &mut l.positions {
                    *p = entry(pos_of(*p), weight);
                }
            }
        }
        out
    }

    pub fn delete(&self, words: &[String]) -> TsVector {
        TsVector { lexemes: self.lexemes.iter().filter(|l| !words.contains(&l.word)).cloned().collect() }
    }

    /// Keep the positions whose weight bit is in `mask`; lexemes left without any are dropped.
    pub fn filter(&self, mask: u8) -> TsVector {
        let lexemes = self
            .lexemes
            .iter()
            .filter_map(|l| {
                let positions: Vec<u16> =
                    l.positions.iter().copied().filter(|p| mask & (1 << weight_of(*p)) != 0).collect();
                (!positions.is_empty()).then(|| Lexeme { word: l.word.clone(), positions })
            })
            .collect();
        TsVector { lexemes }
    }

    /// `||`: positions of `other` are shifted past the last position of `self`.
    pub fn concat(&self, other: &TsVector) -> Result<TsVector> {
        let shift = self.lexemes.iter().flat_map(|l| &l.positions).map(|p| pos_of(*p)).max().unwrap_or(0);
        let mut lexemes = self.lexemes.clone();
        // A lexeme stops taking positions once it is full or holds the last representable one.
        lexemes.extend(other.lexemes.iter().map(|l| {
            let kept = self.find(&l.word).map_or(&[][..], |own| own.positions.as_slice());
            let (mut count, mut last) = (kept.len(), kept.last().map(|p| pos_of(*p)));
            let mut positions = Vec::new();
            for p in &l.positions {
                if count >= MAX_POSITIONS || last == Some(MAX_POSITION) {
                    break;
                }
                let position = clamp_position(u64::from(pos_of(*p)) + u64::from(shift));
                positions.push(entry(position, weight_of(*p)));
                (count, last) = (count + 1, Some(position));
            }
            Lexeme { word: l.word.clone(), positions }
        }));
        TsVector::from_lexemes(lexemes)
    }
}

/// The lexeme scanner of `tsvector` input.
struct Scanner<'a> {
    s: &'a str,
    at: usize,
}

impl Scanner<'_> {
    fn bump(&mut self) -> Option<char> {
        let c = self.s[self.at..].chars().next()?;
        self.at += c.len_utf8();
        Some(c)
    }
    fn peek(&self) -> Option<char> {
        self.s[self.at..].chars().next()
    }

    fn next_lexeme(&mut self, input: &str) -> Result<Option<(String, Vec<u16>)>> {
        let fail = || syntax_error("tsvector", input);
        while self.peek().is_some_and(super::is_space) {
            self.bump();
        }
        let Some(first) = self.bump() else { return Ok(None) };
        let mut word = String::new();
        let escaped = |scan: &mut Self| {
            scan.bump().ok_or_else(|| {
                PgError::new(SqlState::SYNTAX_ERROR, format!("there is no escaped character: \"{input}\""))
            })
        };
        if first == '\'' {
            loop {
                match self.bump() {
                    None => return Err(fail()),
                    Some('\\') => word.push(escaped(self)?),
                    Some('\'') if self.peek() == Some('\'') => {
                        self.bump();
                        word.push('\'');
                    }
                    Some('\'') => break,
                    Some(c) => word.push(c),
                }
            }
        } else {
            word.push(if first == '\\' { escaped(self)? } else { first });
            loop {
                match self.peek() {
                    None => break,
                    Some(c) if super::is_space(c) || c == ':' => break,
                    Some('\\') => {
                        self.bump();
                        word.push(escaped(self)?);
                    }
                    Some(c) => {
                        self.bump();
                        word.push(c);
                    }
                }
            }
        }
        if word.is_empty() {
            return Err(fail());
        }
        let mut positions = Vec::new();
        if self.peek() == Some(':') {
            self.bump();
            loop {
                let digits: String = std::iter::from_fn(|| {
                    let c = self.peek().filter(char::is_ascii_digit)?;
                    self.bump();
                    Some(c)
                })
                .collect();
                if digits.is_empty() {
                    return Err(fail());
                }
                let position = clamp_position(digits.parse::<u64>().unwrap_or(u64::MAX));
                if position == 0 {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("wrong position info in tsvector: \"{input}\""),
                    ));
                }
                let mut weight = 0;
                let done = loop {
                    let w = match self.peek() {
                        None => break true,
                        Some(c) if super::is_space(c) => break true,
                        Some(',') => break false,
                        Some('a' | 'A' | '*') => 3,
                        Some('b' | 'B') => 2,
                        Some('c' | 'C') => 1,
                        Some('d' | 'D') => 0,
                        Some(c) if c.is_ascii_digit() => {
                            self.bump();
                            continue;
                        }
                        Some(_) => return Err(fail()),
                    };
                    if weight != 0 {
                        return Err(fail());
                    }
                    weight = w;
                    self.bump();
                };
                positions.push(entry(position, weight));
                if done {
                    break;
                }
                self.bump();
            }
        }
        Ok(Some((word, positions)))
    }
}

#[cfg(test)]
mod key_tests {
    use crate::tsearch::query::TsQuery;

    #[test]
    fn keys_order_like_pg_cmp() {
        let texts = ["", "a", "b", "a:A", "!a", "a & b", "a | b", "a <-> b", "a <2> b", "a & b & c", "(a | b) & c"];
        let queries: Vec<TsQuery> = texts.iter().map(|t| TsQuery::parse(t).expect("tsquery")).collect();
        let key = |q: &TsQuery| {
            let mut out = Vec::new();
            q.key_body(&mut out);
            out
        };
        for a in &queries {
            for b in &queries {
                assert_eq!(key(a).cmp(&key(b)), a.pg_cmp(b), "{a:?} {b:?}");
            }
        }
    }
}
