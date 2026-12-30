// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Record/JSON parsing and hash-chain verification helpers for [`super::AuditLog`].
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

use super::{AuditEvent, AuditRecord, MAX_LINE_BYTES, TailDigest, VerifyReport};

pub(super) fn verify_chain_from(
    mut file: &File,
    start_offset: u64,
    start_seq: u64,
    start_prev_hash: String,
) -> Result<(VerifyReport, Option<TailDigest>)> {
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot seek audit log: {err}")))?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut expected_seq: u64 = start_seq;
    let mut expected_prev = start_prev_hash;
    let mut first_seq = None;
    let mut last_seq = None;
    let mut count: u64 = 0;
    let mut pos = start_offset;
    let mut last_tail = None;

    loop {
        line_buf.clear();
        let read = (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line_buf)
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot read audit log: {err}")))?;
        if read == 0 {
            break;
        }
        let line_no = start_seq.saturating_add(count);
        let line_offset = pos;
        pos = pos.saturating_add(read as u64);
        if line_buf.len() > MAX_LINE_BYTES && !line_buf.ends_with(b"\n") {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: record exceeds {MAX_LINE_BYTES} byte limit"),
            ), last_tail));
        }
        if !line_buf.ends_with(b"\n") {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                "truncated audit log: missing trailing newline".into(),
            ), last_tail));
        }
        let raw_line = &line_buf[..line_buf.len() - 1];
        if raw_line.len() > MAX_LINE_BYTES {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: record exceeds {MAX_LINE_BYTES} byte limit"),
            ), last_tail));
        }
        let line = match std::str::from_utf8(raw_line) {
            Ok(s) => s,
            Err(err) => {
                return Ok((invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: audit log is not valid UTF-8: {err}"),
                ), last_tail));
            }
        };
        if line.is_empty() || line.ends_with('\r') {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: empty or non-LF terminated record"),
            ), last_tail));
        }
        let rec = match parse_record(line) {
            Ok(rec) => rec,
            Err(msg) => {
                return Ok((invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: {msg}"),
                ), last_tail));
            }
        };
        if rec.seq != expected_seq {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: expected seq {expected_seq}, found {}", rec.seq),
            ), last_tail));
        }
        if rec.prev_hash != expected_prev {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: prev_hash mismatch"),
            ), last_tail));
        }
        let event = AuditEvent {
            event: rec.event.clone(),
            user: rec.user.clone(),
            database: rec.database.clone(),
            branch: rec.branch.clone(),
            client: rec.client.clone(),
            detail: rec.detail.clone(),
        };
        let without_hash = canonical_without_hash(rec.seq, rec.ts_unix_ms, &event, &rec.prev_hash);
        let expected_hash = compute_hash(&rec.prev_hash, &without_hash);
        if rec.hash != expected_hash {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: hash mismatch"),
            ), last_tail));
        }
        let mut expected_line = String::with_capacity(without_hash.len() + expected_hash.len() + 10);
        expected_line.push_str(&without_hash[..without_hash.len() - 1]);
        let _ = write!(expected_line, ",\"hash\":\"{expected_hash}\"}}");
        if line != expected_line {
            return Ok((invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: non-canonical JSON record"),
            ), last_tail));
        }
        if first_seq.is_none() {
            first_seq = Some(rec.seq);
        }
        last_seq = Some(rec.seq);
        last_tail = Some(TailDigest::compute(line_offset, &line_buf));
        count = count.saturating_add(1);
        expected_seq = match expected_seq.checked_add(1) {
            Some(next) => next,
            None => {
                return Ok((invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: sequence overflow"),
                ), last_tail));
            }
        };
        expected_prev = rec.hash;
    }

    Ok((VerifyReport {
        records: count,
        valid: true,
        first_seq,
        last_seq,
        head_hash: expected_prev,
        error: None,
    }, last_tail))
}

fn invalid_report(
    records: u64,
    first_seq: Option<u64>,
    last_seq: Option<u64>,
    head_hash: String,
    error: String,
) -> VerifyReport {
    VerifyReport {
        records,
        valid: false,
        first_seq,
        last_seq,
        head_hash,
        error: Some(error),
    }
}

pub(super) fn compute_hash(prev_hash: &str, canonical_without_hash: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(canonical_without_hash.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(super) fn canonical_without_hash(
    seq: u64,
    ts_unix_ms: u64,
    event: &AuditEvent,
    prev_hash: &str,
) -> String {
    let mut out = String::with_capacity(256);
    let _ = write!(out, "{{\"seq\":{seq},\"ts_unix_ms\":{ts_unix_ms},\"event\":");
    write_json_str(&mut out, &event.event);
    out.push_str(",\"user\":");
    write_json_str(&mut out, &event.user);
    out.push_str(",\"database\":");
    write_json_str(&mut out, &event.database);
    out.push_str(",\"branch\":");
    write_json_str(&mut out, &event.branch);
    out.push_str(",\"client\":");
    write_json_str(&mut out, &event.client);
    out.push_str(",\"detail\":");
    write_json_str(&mut out, &event.detail);
    out.push_str(",\"prev_hash\":");
    write_json_str(&mut out, prev_hash);
    out.push('}');
    out
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self { bytes: input.as_bytes(), pos: 0 }
    }

    fn expect_byte(&mut self, expected: u8) -> io::Result<()> {
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected JSON token"))
        }
    }

    fn parse_u64(&mut self) -> io::Result<u64> {
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected unsigned integer"));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid number"))?;
        if s.len() > 1 && s.starts_with('0') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "leading zero in integer"));
        }
        s.parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "integer out of range"))
    }

    fn parse_hex4(&mut self) -> io::Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated unicode escape"))?;
        let s = std::str::from_utf8(slice)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid unicode escape"))?;
        self.pos += 4;
        u16::from_str_radix(s, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid hex escape"))
    }

    fn parse_str(&mut self) -> io::Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unescaped control character"));
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated escape"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "missing low surrogate",
                                ));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "invalid low surrogate",
                                ));
                            }
                            let combined =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            char::from_u32(combined).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidData, "invalid scalar value")
                            })?
                        } else {
                            char::from_u32(code as u32).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidData, "invalid unicode scalar")
                            })?
                        };
                        out.push(ch);
                    }
                    _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid escape sequence")),
                }
                continue;
            }
            if b.is_ascii() {
                out.push(b as char);
                self.pos += 1;
            } else {
                let tail = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"))?;
                let ch = tail
                    .chars()
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated UTF-8"))?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "unterminated JSON string"))
    }

    fn expect_key(&mut self, expected: &str) -> io::Result<()> {
        let key = self.parse_str()?;
        if key != expected {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected JSON field"));
        }
        self.expect_byte(b':')
    }
}

fn parse_record(line: &str) -> std::result::Result<AuditRecord, String> {
    let mut c = JsonCursor::new(line);
    let mut parse = || -> io::Result<AuditRecord> {
        c.expect_byte(b'{')?;
        c.expect_key("seq")?;
        let seq = c.parse_u64()?;
        c.expect_byte(b',')?;
        c.expect_key("ts_unix_ms")?;
        let ts_unix_ms = c.parse_u64()?;
        c.expect_byte(b',')?;
        c.expect_key("event")?;
        let event = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("user")?;
        let user = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("database")?;
        let database = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("branch")?;
        let branch = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("client")?;
        let client = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("detail")?;
        let detail = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("prev_hash")?;
        let prev_hash = c.parse_str()?;
        c.expect_byte(b',')?;
        c.expect_key("hash")?;
        let hash = c.parse_str()?;
        c.expect_byte(b'}')?;
        if c.pos != c.bytes.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing data after JSON object"));
        }
        Ok(AuditRecord {
            seq,
            ts_unix_ms,
            event,
            user,
            database,
            branch,
            client,
            detail,
            prev_hash,
            hash,
        })
    };
    parse().map_err(|err| err.to_string())
}
