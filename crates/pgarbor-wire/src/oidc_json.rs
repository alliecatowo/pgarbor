// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Strict zero-dependency RFC 8259 JSON parser (rejects duplicate keys and trailing bytes).
use std::collections::BTreeMap;

use super::{JsonValue, MAX_JSON_DEPTH};

pub(super) fn parse_json_object(input: &str) -> std::result::Result<BTreeMap<String, JsonValue>, ()> {
    let mut parser = JsonParser { bytes: input.as_bytes(), pos: 0 };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() { return Err(()); }
    match value { JsonValue::Object(map) => Ok(map), _ => Err(()) }
}

struct JsonParser<'a> { bytes: &'a [u8], pos: usize }

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> { self.bytes.get(self.pos).copied() }
    fn next(&mut self) -> Option<u8> { let b = self.peek()?; self.pos += 1; Some(b) }
    fn skip_ws(&mut self) { while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) { self.pos += 1; } }

    fn expect(&mut self, expected: &[u8]) -> std::result::Result<(), ()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn parse_value(&mut self, depth: usize) -> std::result::Result<JsonValue, ()> {
        if depth > MAX_JSON_DEPTH { return Err(()); }
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'{' => self.parse_object(depth + 1).map(JsonValue::Object),
            b'[' => self.parse_array(depth + 1).map(JsonValue::Array),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => { self.expect(b"true")?; Ok(JsonValue::Bool(true)) }
            b'f' => { self.expect(b"false")?; Ok(JsonValue::Bool(false)) }
            b'n' => { self.expect(b"null")?; Ok(JsonValue::Null) }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(()),
        }
    }

    fn parse_object(&mut self, depth: usize) -> std::result::Result<BTreeMap<String, JsonValue>, ()> {
        self.next();
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') { self.next(); return Ok(map); }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') { return Err(()); }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(b':') { return Err(()); }
            if map.insert(key, self.parse_value(depth)?).is_some() { return Err(()); }
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b'}') => return Ok(map),
                _ => return Err(()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> std::result::Result<Vec<JsonValue>, ()> {
        self.next();
        self.skip_ws();
        let mut out = Vec::new();
        if self.peek() == Some(b']') { self.next(); return Ok(out); }
        loop {
            out.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b']') => return Ok(out),
                _ => return Err(()),
            }
        }
    }

    fn parse_string(&mut self) -> std::result::Result<String, ()> {
        if self.next() != Some(b'"') { return Err(()); }
        let mut out = String::new();
        loop {
            match self.next().ok_or(())? {
                b'"' => return Ok(out),
                0x00..=0x1f => return Err(()),
                b'\\' => match self.next().ok_or(())? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' | b'f' | b'n' | b'r' | b't' => return Err(()),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let code = if (0xd800..=0xdbff).contains(&first) {
                            if self.next() != Some(b'\\') || self.next() != Some(b'u') { return Err(()); }
                            let second = self.parse_hex4()?;
                            if !(0xdc00..=0xdfff).contains(&second) { return Err(()); }
                            0x10000 + ((u32::from(first - 0xd800)) << 10) + u32::from(second - 0xdc00)
                        } else if (0xdc00..=0xdfff).contains(&first) {
                            return Err(());
                        } else {
                            u32::from(first)
                        };
                        if code < 0x20 { return Err(()); }
                        out.push(char::from_u32(code).ok_or(())?);
                    }
                    _ => return Err(()),
                },
                b @ 0x20..=0x7f => out.push(b as char),
                b => {
                    let start = self.pos - 1;
                    let width = match b { 0xc0..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf7 => 4, _ => return Err(()) };
                    let end = start.checked_add(width).ok_or(())?;
                    out.push_str(std::str::from_utf8(self.bytes.get(start..end).ok_or(())?).map_err(|_| ())?);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> std::result::Result<u16, ()> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or(())?;
        if !slice.iter().all(u8::is_ascii_hexdigit) { return Err(()); }
        self.pos += 4;
        u16::from_str_radix(std::str::from_utf8(slice).map_err(|_| ())?, 16).map_err(|_| ())
    }

    fn parse_digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) { self.pos += 1; }
        self.pos - start
    }

    fn parse_number(&mut self) -> std::result::Result<JsonValue, ()> {
        let start = self.pos;
        if self.peek() == Some(b'-') { self.next(); }
        match self.next() {
            Some(b'0') => {}
            Some(b'1'..=b'9') => { self.parse_digits(); }
            _ => return Err(()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.next();
            if self.parse_digits() == 0 { return Err(()); }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.next();
            if matches!(self.peek(), Some(b'+' | b'-')) { self.next(); }
            if self.parse_digits() == 0 { return Err(()); }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        if is_float {
            let f = s.parse::<f64>().map_err(|_| ())?;
            f.is_finite().then_some(JsonValue::Float(f)).ok_or(())
        } else {
            s.parse::<i64>().map(JsonValue::Int).map_err(|_| ())
        }
    }
}
