//! Minimal strict JSON codec and hex helpers for Time-Capsule JSONL records.

use std::collections::BTreeMap;

use pgarbor_common::{PgError, Result};

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes { out.push(HEX[(b >> 4) as usize] as char); out.push(HEX[(b & 0x0f) as usize] as char); }
    out
}

pub(crate) fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""), '\\' => out.push_str("\\\\"), '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"), '\t' => out.push_str("\\t"), '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"), c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn push_kv_str(out: &mut String, key: &str, val: &str, first: bool) { if !first { out.push(','); } push_json_str(out, key); out.push(':'); push_json_str(out, val); }
pub(crate) fn push_kv_u64(out: &mut String, key: &str, val: u64, first: bool) { if !first { out.push(','); } push_json_str(out, key); out.push(':'); out.push_str(&val.to_string()); }

#[derive(Clone, Debug)]
pub(crate) enum JsonVal { U64(u64), Str(String), Arr(Vec<String>), Null }

pub(crate) struct JsonCursor<'a> { pub(crate) src: &'a [u8], pub(crate) pos: usize }

impl JsonCursor<'_> {
    pub(crate) fn peek(&mut self) -> Option<u8> { while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() { self.pos += 1; } self.src.get(self.pos).copied() }
    fn eat(&mut self, expected: u8) -> Result<()> {
        if self.peek() != Some(expected) { return Err(PgError::corruption(format!("capsule JSON expected '{}'", expected as char))); }
        self.pos += 1; Ok(())
    }
    fn parse_str(&mut self) -> Result<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos]; self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.src.get(self.pos).copied().ok_or_else(|| PgError::corruption("unterminated JSON escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'), b'\\' => out.push('\\'), b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'), b'f' => out.push('\u{0C}'), b'n' => out.push('\n'),
                        b'r' => out.push('\r'), b't' => out.push('\t'),
                        b'u' => {
                            let h4 = |p: usize| -> Result<u16> {
                                let end = p.checked_add(4).filter(|&e| e <= self.src.len()).ok_or_else(|| PgError::corruption("truncated \\uXXXX escape"))?;
                                let hex = std::str::from_utf8(&self.src[p..end]).map_err(|_| PgError::corruption("bad \\uXXXX escape"))?;
                                u16::from_str_radix(hex, 16).map_err(|_| PgError::corruption("bad \\uXXXX hex"))
                            };
                            let u1 = h4(self.pos)?; self.pos += 4;
                            let code = if (0xD800..=0xDBFF).contains(&u1) {
                                if self.src.get(self.pos..self.pos + 2) != Some(b"\\u") { return Err(PgError::corruption("lone high surrogate")); }
                                self.pos += 2; let u2 = h4(self.pos)?;
                                if !(0xDC00..=0xDFFF).contains(&u2) { return Err(PgError::corruption("invalid low surrogate")); }
                                self.pos += 4; 0x10000 + (((u1 - 0xD800) as u32) << 10) + ((u2 - 0xDC00) as u32)
                            } else { u32::from(u1) };
                            out.push(char::from_u32(code).ok_or_else(|| PgError::corruption("invalid unicode scalar"))?);
                        }
                        _ => return Err(PgError::corruption("unsupported JSON escape sequence")),
                    }
                }
                c if c < 0x80 => out.push(c as char),
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.src.len() && self.src[self.pos] >= 0x80 { self.pos += 1; }
                    out.push_str(std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| PgError::corruption("invalid UTF-8 in JSON string"))?);
                }
            }
        }
        Err(PgError::corruption("unterminated JSON string"))
    }
    fn parse_val(&mut self) -> Result<JsonVal> {
        match self.peek() {
            Some(b'"') => Ok(JsonVal::Str(self.parse_str()?)),
            Some(b'[') => {
                self.pos += 1; let mut items = Vec::new();
                if self.peek() != Some(b']') { loop { items.push(self.parse_str()?); if self.peek() == Some(b',') { self.pos += 1; } else { break; } } }
                self.eat(b']')?; Ok(JsonVal::Arr(items))
            }
            Some(b'n') if self.src.get(self.pos..self.pos + 4) == Some(b"null") => { self.pos += 4; Ok(JsonVal::Null) }
            Some(d) if d.is_ascii_digit() => {
                let start = self.pos; while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() { self.pos += 1; }
                let text = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| PgError::corruption("bad integer"))?;
                Ok(JsonVal::U64(text.parse::<u64>().map_err(|_| PgError::corruption("capsule integer out of u64 range"))?))
            }
            _ => Err(PgError::corruption("unexpected token in capsule JSON")),
        }
    }
    pub(crate) fn parse_object(&mut self) -> Result<BTreeMap<String, JsonVal>> {
        self.eat(b'{')?; let mut map = BTreeMap::new();
        if self.peek() != Some(b'}') {
            loop {
                let key = self.parse_str()?; self.eat(b':')?; let val = self.parse_val()?;
                if map.insert(key, val).is_some() { return Err(PgError::corruption("duplicate key in capsule JSON")); }
                if self.peek() == Some(b',') { self.pos += 1; } else { break; }
            }
        }
        self.eat(b'}')?; Ok(map)
    }
}

pub(crate) fn req_u64(map: &BTreeMap<String, JsonVal>, key: &str) -> Result<u64> {
    match map.get(key) { Some(JsonVal::U64(v)) => Ok(*v), _ => Err(PgError::corruption(format!("capsule record missing or bad u64 \"{key}\""))) }
}
pub(crate) fn req_str(map: &BTreeMap<String, JsonVal>, key: &str) -> Result<String> {
    match map.get(key) { Some(JsonVal::Str(s)) => Ok(s.clone()), _ => Err(PgError::corruption(format!("capsule record missing or bad string \"{key}\""))) }
}
