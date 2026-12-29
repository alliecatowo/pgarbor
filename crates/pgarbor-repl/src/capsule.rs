//! Portable single-file JSONL Time-Capsule workload recorder, deterministic PII
//! redactor, and exact-order replay verifier (`Pillar 3`).
//!
//! Schema per line: `seq`, `ts_unix_ms`, `session_id`, `branch`, `sql`, `params`,
//! `row_count`, `sqlstate`, `duration_us`, `sha256_rows`.
//! Zero extra dependencies: reuses `sha2::Sha256` and a strict embedded JSON codec.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

#[path = "capsule_json.rs"]
mod json;
pub(crate) use json::{hex_lower, push_json_str, push_kv_str, push_kv_u64};
use json::{req_str, req_u64, JsonCursor, JsonVal};

/// Current capsule JSONL record schema version.
pub const CAPSULE_FORMAT_VERSION: u32 = 1;
/// Hard upper bound on a single JSONL line read from disk (16 MiB).
pub const MAX_CAPSULE_LINE_LEN: usize = 16 * 1024 * 1024;

/// A single recorded SQL execution event in a Time-Capsule JSONL stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapsuleEvent {
    pub seq: u64, pub ts_unix_ms: u64, pub session_id: String, pub branch: String,
    pub sql: String, pub params: Vec<String>, pub row_count: u64,
    pub sqlstate: Option<String>, pub duration_us: u64, pub sha256_rows: String,
}

impl CapsuleEvent {
    /// Encode this event as a single-line JSON object (without trailing newline).
    pub fn to_json_line(&self) -> String {
        let mut out = String::with_capacity(self.sql.len() + 192);
        out.push('{');
        push_kv_u64(&mut out, "seq", self.seq, true);
        push_kv_u64(&mut out, "ts_unix_ms", self.ts_unix_ms, false);
        push_kv_str(&mut out, "session_id", &self.session_id, false);
        push_kv_str(&mut out, "branch", &self.branch, false);
        push_kv_str(&mut out, "sql", &self.sql, false);
        out.push_str(",\"params\":[");
        for (i, p) in self.params.iter().enumerate() { if i > 0 { out.push(','); } push_json_str(&mut out, p); }
        out.push(']');
        push_kv_u64(&mut out, "row_count", self.row_count, false);
        out.push_str(",\"sqlstate\":");
        match &self.sqlstate { Some(code) => push_json_str(&mut out, code), None => out.push_str("null") }
        push_kv_u64(&mut out, "duration_us", self.duration_us, false);
        push_kv_str(&mut out, "sha256_rows", &self.sha256_rows, false);
        out.push('}');
        out
    }

    /// Decode a single JSONL line into a [`CapsuleEvent`].
    pub fn from_json_line(line: &str) -> Result<Self> {
        let mut cur = JsonCursor { src: line.as_bytes(), pos: 0 };
        let map = cur.parse_object()?;
        if cur.peek().is_some() { return Err(PgError::corruption("trailing bytes in capsule JSONL record")); }
        let params = match map.get("params") {
            Some(JsonVal::Arr(items)) => items.clone(),
            _ => return Err(PgError::corruption("capsule field \"params\" must be a string array")),
        };
        let sqlstate = match map.get("sqlstate") {
            Some(JsonVal::Null) => None, Some(JsonVal::Str(s)) => Some(s.clone()),
            _ => return Err(PgError::corruption("capsule field \"sqlstate\" must be string or null")),
        };
        Ok(Self {
            seq: req_u64(&map, "seq")?, ts_unix_ms: req_u64(&map, "ts_unix_ms")?,
            session_id: req_str(&map, "session_id")?, branch: req_str(&map, "branch")?,
            sql: req_str(&map, "sql")?, params, row_count: req_u64(&map, "row_count")?,
            sqlstate, duration_us: req_u64(&map, "duration_us")?, sha256_rows: req_str(&map, "sha256_rows")?,
        })
    }

    /// Return a copy with SQL literals and parameter PII deterministically redacted.
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        let (sql, secret_params) = redact_sql_inner(&self.sql);
        copy.sql = sql;
        copy.params = self.params.iter().enumerate().map(|(i, p)| {
            if secret_params.contains(&(i + 1)) { "[REDACTED_SECRET]".into() } else { redact_pii_text(p) }
        }).collect();
        copy
    }
}

/// Deterministic SHA-256 hex digest over length-prefixed rows and column values.
pub fn hash_rows(rows: &[Vec<String>]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((rows.len() as u64).to_le_bytes());
    for row in rows {
        hasher.update((row.len() as u64).to_le_bytes());
        for col in row {
            hasher.update((col.len() as u64).to_le_bytes());
            hasher.update(col.as_bytes());
        }
    }
    hex_lower(&hasher.finalize())
}

/// Lowercase hex SHA-256 digest of an arbitrary byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String { hex_lower(&Sha256::digest(bytes)) }

/// Streaming JSONL writer for Time-Capsule recordings.
pub struct CapsuleWriter<W: Write> {
    writer: W,
    redact: bool,
    next_seq: u64,
    events_written: u64,
}

impl<W: Write> CapsuleWriter<W> {
    pub fn new(writer: W, redact: bool) -> Self {
        Self { writer, redact, next_seq: 1, events_written: 0 }
    }

    /// Write an event using its existing `seq` (applying redaction if enabled).
    pub fn write_event(&mut self, event: &CapsuleEvent) -> Result<()> {
        let line = if self.redact { event.redacted().to_json_line() } else { event.to_json_line() };
        self.write_line(&line)?;
        if event.seq >= self.next_seq { self.next_seq = event.seq.saturating_add(1); }
        Ok(())
    }
    pub fn record_event(&mut self, mut event: CapsuleEvent) -> Result<CapsuleEvent> {
        event.seq = self.next_seq; self.next_seq = self.next_seq.saturating_add(1);
        if self.redact { event = event.redacted(); }
        self.write_line(&event.to_json_line())?; Ok(event)
    }
    pub fn flush(&mut self) -> Result<()> { self.writer.flush().map_err(|e| PgError::io("could not flush capsule writer", &e)) }
    pub fn events_written(&self) -> u64 { self.events_written }
    pub fn into_inner(self) -> W { self.writer }
    fn write_line(&mut self, line: &str) -> Result<()> {
        self.writer.write_all(line.as_bytes()).and_then(|()| self.writer.write_all(b"\n"))
            .map_err(|e| PgError::io("could not write capsule event", &e))?;
        self.events_written += 1; Ok(())
    }
}

impl CapsuleWriter<BufWriter<File>> {
    /// Create or truncate a capsule JSONL file at `path` (owner-only `0o600` on Unix).
    pub fn create(path: impl AsRef<Path>, redact: bool) -> Result<Self> {
        let p = path.as_ref();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(p)
            .map_err(|e| PgError::io(&format!("could not create capsule file \"{}\"", p.display()), &e))?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self::new(BufWriter::new(file), redact))
    }
}

/// Read all events from a JSONL capsule stream, skipping blank lines.
pub fn read_capsule<R: BufRead>(mut reader: R) -> Result<Vec<CapsuleEvent>> {
    let (mut events, mut buf) = (Vec::new(), Vec::new());
    loop {
        buf.clear();
        let n = reader.by_ref().take(MAX_CAPSULE_LINE_LEN as u64 + 1).read_until(b'\n', &mut buf)
            .map_err(|e| PgError::io("could not read capsule stream", &e))?;
        if n == 0 { break; }
        if buf.len() > MAX_CAPSULE_LINE_LEN {
            return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("capsule JSONL line exceeds limit ({MAX_CAPSULE_LINE_LEN} bytes)")));
        }
        let line = std::str::from_utf8(&buf).map_err(|_| PgError::corruption("capsule JSONL line is not valid UTF-8"))?.trim();
        if !line.is_empty() { events.push(CapsuleEvent::from_json_line(line)?); }
    }
    Ok(events)
}

/// Read all events from a capsule JSONL file on disk.
pub fn read_capsule_file(path: impl AsRef<Path>) -> Result<Vec<CapsuleEvent>> {
    let p = path.as_ref();
    let file = File::open(p)
        .map_err(|e| PgError::io(&format!("could not open capsule file \"{}\"", p.display()), &e))?;
    read_capsule(BufReader::new(file))
}

/// Outcome returned by a replay executor callback for a single event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayOutcome {
    pub row_count: u64,
    pub sqlstate: Option<String>,
    pub sha256_rows: String,
}

/// Category of divergence observed during capsule replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MismatchKind { SqlState, RowCount, RowHash }

impl MismatchKind {
    pub fn as_str(self) -> &'static str {
        match self { Self::SqlState => "sqlstate", Self::RowCount => "row_count", Self::RowHash => "row_hash" }
    }
}

/// One recorded-vs-replayed divergence entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayMismatch { pub seq: u64, pub branch: String, pub sql: String, pub kind: MismatchKind, pub expected: String, pub actual: String }

/// Aggregate result of replaying a capsule stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplayReport { pub total: u64, pub matched: u64, pub sqlstate_mismatches: u64, pub row_count_mismatches: u64, pub hash_mismatches: u64, pub mismatches: Vec<ReplayMismatch> }

impl ReplayReport {
    pub fn is_clean(&self) -> bool { self.matched == self.total && self.mismatches.is_empty() }
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(192 + self.mismatches.len() * 128);
        out.push('{');
        push_kv_u64(&mut out, "total", self.total, true);
        push_kv_u64(&mut out, "matched", self.matched, false);
        push_kv_u64(&mut out, "sqlstate_mismatches", self.sqlstate_mismatches, false);
        push_kv_u64(&mut out, "row_count_mismatches", self.row_count_mismatches, false);
        push_kv_u64(&mut out, "hash_mismatches", self.hash_mismatches, false);
        out.push_str(",\"mismatches\":[");
        for (i, m) in self.mismatches.iter().enumerate() {
            if i > 0 { out.push(','); }
            out.push('{');
            push_kv_u64(&mut out, "seq", m.seq, true);
            push_kv_str(&mut out, "branch", &m.branch, false);
            push_kv_str(&mut out, "sql", &m.sql, false);
            push_kv_str(&mut out, "kind", m.kind.as_str(), false);
            push_kv_str(&mut out, "expected", &m.expected, false);
            push_kv_str(&mut out, "actual", &m.actual, false);
            out.push('}');
        }
        out.push_str("]}");
        out
    }
}

/// Replay `events` in exact recorded order through `exec` and diff outcomes.
pub fn replay_capsule<F: FnMut(&CapsuleEvent) -> ReplayOutcome>(events: &[CapsuleEvent], mut exec: F) -> ReplayReport {
    let mut report = ReplayReport::default();
    for event in events {
        report.total += 1;
        let actual = exec(event);
        let mut diverged = false;
        let mut record = |kind: MismatchKind, expected: String, actual: String| {
            match kind { MismatchKind::SqlState => report.sqlstate_mismatches += 1, MismatchKind::RowCount => report.row_count_mismatches += 1, MismatchKind::RowHash => report.hash_mismatches += 1 }
            report.mismatches.push(ReplayMismatch { seq: event.seq, branch: event.branch.clone(), sql: event.sql.clone(), kind, expected, actual });
            diverged = true;
        };
        if actual.sqlstate != event.sqlstate { record(MismatchKind::SqlState, event.sqlstate.clone().unwrap_or_else(|| "OK".into()), actual.sqlstate.unwrap_or_else(|| "OK".into())); }
        if actual.row_count != event.row_count { record(MismatchKind::RowCount, event.row_count.to_string(), actual.row_count.to_string()); }
        if actual.sha256_rows != event.sha256_rows { record(MismatchKind::RowHash, event.sha256_rows.clone(), actual.sha256_rows); }
        if !diverged { report.matched += 1; }
    }
    report
}

/// Read a capsule JSONL file from disk and replay it through `exec`.
pub fn replay_capsule_file<F: FnMut(&CapsuleEvent) -> ReplayOutcome>(path: impl AsRef<Path>, exec: F) -> Result<ReplayReport> {
    Ok(replay_capsule(&read_capsule_file(path)?, exec))
}

const MAX_REDACT_DEPTH: usize = 8;

struct KvFrame { depth: usize, arg_idx: usize, key_is_secret: bool }

/// Deterministically redact PII inside SQL string literals while preserving SQL structure.
/// Masks secret/password/token literals (`[REDACTED_SECRET]`), emails (`[REDACTED_EMAIL]`),
/// SSNs (`[REDACTED_SSN]`), and credit-card-like digit runs (`[REDACTED_CC]`).
pub fn redact_sql_literals(sql: &str) -> String { redact_sql_inner(sql).0 }

fn redact_sql_inner(sql: &str) -> (String, Vec<usize>) { redact_sql_depth(sql, 0) }

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    i += 2; let mut d = 1usize;
    while i < bytes.len() && d > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') { d += 1; i += 2; }
        else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') { d -= 1; i += 2; }
        else { i += 1; }
    }
    i
}

fn sql_mentions_secret(s: &str) -> bool {
    let mut start = None::<usize>;
    for (idx, b) in s.bytes().enumerate() {
        if is_ident_char(b) {
            if start.is_none() { start = Some(idx); }
        } else if let Some(st) = start.take() && is_secret_key(&s[st..idx].to_ascii_lowercase()) {
            return true;
        }
    }
    start.is_some_and(|st| is_secret_key(&s[st..].to_ascii_lowercase()))
}

fn push_exec_tail(tail: &mut String, piece: &str) {
    for ch in piece.chars() {
        tail.push(ch.to_ascii_lowercase());
    }
    if tail.len() > 64 {
        let mut cut = tail.len() - 64;
        while !tail.is_char_boundary(cut) { cut += 1; }
        tail.drain(0..cut);
    }
}

fn redact_sql_depth(sql: &str, depth: usize) -> (String, Vec<usize>) {
    if depth >= MAX_REDACT_DEPTH { return ("[REDACTED_SECRET]".into(), Vec::new()); }
    let bytes = sql.as_bytes();
    let (mut out, mut secret_params) = (String::with_capacity(sql.len()), Vec::new());
    let (mut i, mut last_ident) = (0usize, String::new());
    let (mut pending_cols, mut insert_cols) = (Vec::<String>::new(), Vec::<String>::new());
    let mut values_cols: Option<(Vec<String>, usize, bool)> = None;
    let mut select_cols: Option<(Vec<String>, usize, usize)> = None;
    let (mut saw_insert, mut saw_update, mut saw_update_set, mut saw_update_set_lhs) = (false, false, false, false);
    let (mut capturing_cols, mut paren_depth, mut in_insert_from) = (false, 0usize, false);
    let (mut saw_do, mut saw_execute, mut saw_execute_schema, mut saw_execute_dot, mut saw_do_lang) = (false, false, false, false, false);
    let (mut exec_dyn, mut exec_dyn_secret, mut just_saw_exec_lit, mut last_exec_secret) = (false, false, false, false);
    let (mut exec_cast_expect, mut exec_cast_after_ident, mut exec_cast_saw_dot) = (false, false, false);
    let mut exec_cast_typmod_depth: Option<usize> = None;
    let (mut saw_exec_cast_kw, mut exec_cast_parens) = (false, Vec::<usize>::new());
    let mut exec_concat_tail = String::new();
    let (mut saw_create, mut saw_create_or, mut saw_create_fn, mut saw_fn_as) = (false, false, false, false);
    let (mut pending_set_cfg, mut set_cfg_stack) = (false, Vec::<(u8, usize)>::new());
    let (mut pending_kv_fn, mut kv_frames) = (false, Vec::<KvFrame>::new());
    let (mut pending_wrap_fn, mut secret_fn_depths) = (false, Vec::<usize>::new());
    let (mut secret_rhs_frames, mut case_stack, mut saw_json_arrow) = (Vec::<(usize, bool)>::new(), Vec::<(usize, bool, bool)>::new(), false);
    while i < bytes.len() {
        let b = bytes[i];
        let active = set_cfg_stack.last().is_some_and(|&(st, _)| st == 3) || kv_frames.last().is_some_and(|f| f.arg_idx % 2 == 1 && f.key_is_secret)
            || !secret_fn_depths.is_empty() || secret_rhs_frames.last().is_some_and(|&(_, on)| on) || case_stack.last().is_some_and(|&(_, sec, res)| sec && res)
            || is_secret_key(&last_ident) || values_cols.as_ref().and_then(|(c, idx, _)| c.get(*idx)).is_some_and(|n| is_secret_key(n))
            || select_cols.as_ref().and_then(|(c, idx, _)| c.get(*idx)).is_some_and(|n| is_secret_key(n));
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let s = i; while i < bytes.len() && bytes[i] != b'\n' { i += 1; } out.push_str(&sql[s..i]);
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let s = i; i = skip_block_comment(bytes, i); out.push_str(&sql[s..i]);
        } else if (b == b'-' || b == b'#') && bytes.get(i + 1) == Some(&b'>') {
            let n = if bytes.get(i + 2) == Some(&b'>') { 3 } else { 2 };
            out.push_str(&sql[i..i + n]); i += n; saw_json_arrow = true; last_ident.clear();
        } else if ((b == b'U' || b == b'u') && bytes.get(i + 1) == Some(&b'&') && bytes.get(i + 2) == Some(&b'"') && (i == 0 || !is_ident_char(bytes[i - 1]))) || b == b'"' {
            let is_uni = b != b'"'; let s = i; if is_uni { i += 2; }
            i += 1; let cs = i; let (mut inner_end, mut has_close) = (i, false);
            while i < bytes.len() {
                if bytes[i] == b'"' { inner_end = i; i += 1; if bytes.get(i) == Some(&b'"') { i += 1; continue; } has_close = true; break; }
                i += 1;
            }
            let inner = &sql[cs..if has_close { inner_end } else { i }]; let mut uesc_char = '\\';
            if is_uni && has_close && let Some((end_pos, ec)) = parse_uescape(sql, i) { uesc_char = ec; i = end_pos; }
            out.push_str(&sql[s..i]);
            let unq = inner.replace("\"\"", "\"");
            let lower = if is_uni { decode_pg_unicode_escapes(&unq, uesc_char) } else { unq }.to_ascii_lowercase();
            pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false; saw_json_arrow = false;
            let was_saw_execute = saw_execute;
            let was_saw_execute_dot = saw_execute_dot;
            saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; saw_exec_cast_kw = false;
            if saw_do_lang { saw_do_lang = false; } else { saw_do = false; }
            if was_saw_execute || was_saw_execute_dot {
                if is_exec_dyn_fn(&lower) {
                    exec_dyn = true;
                } else if was_saw_execute && lower == "pg_catalog" {
                    saw_execute_schema = true;
                }
            }
            let prev_exec_cast_expect = exec_cast_expect;
            exec_cast_expect = false;
            exec_cast_after_ident = prev_exec_cast_expect;
            just_saw_exec_lit = prev_exec_cast_expect;
            if !prev_exec_cast_expect { exec_cast_saw_dot = false; exec_cast_typmod_depth = None; }
            dispatch_fn_ident(&lower, &mut pending_set_cfg, &mut pending_kv_fn, &mut pending_wrap_fn);
            if capturing_cols && paren_depth == 1 { pending_cols.push(lower.clone()); }
            if !is_skip_ident(&lower) { last_ident = lower; }
        } else if ((b == b'U' || b == b'u') && bytes.get(i + 1) == Some(&b'&') && bytes.get(i + 2) == Some(&b'\'')
                    && (i == 0 || !is_ident_char(bytes[i - 1])))
               || ((b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !is_ident_char(bytes[i - 1])))
               || b == b'\''
        {
            let is_uni = (b == b'U' || b == b'u') && bytes.get(i + 1) == Some(&b'&');
            let is_esc = !is_uni && b != b'\'';
            if is_uni { out.push(b as char); out.push('&'); i += 2; }
            else if is_esc { out.push(b as char); i += 1; }
            out.push('\''); i += 1; let cs = i;
            while i < bytes.len() {
                if is_esc && bytes[i] == b'\\' && i + 1 < bytes.len() { i += 2; continue; }
                if bytes[i] == b'\'' { if bytes.get(i + 1) == Some(&b'\'') { i += 2; continue; } break; }
                i += 1;
            }
            let inner = &sql[cs..i]; let has_close = i < bytes.len(); if has_close { i += 1; }
            let (mut uesc_suffix, mut uesc_char) = (None::<&str>, '\\');
            if is_uni && has_close && let Some((end_pos, ec)) = parse_uescape(sql, i) { uesc_char = ec; uesc_suffix = Some(&sql[i..end_pos]); i = end_pos; }
            let decoded_owned = if is_uni { Some(decode_pg_unicode_escapes(&inner.replace("''", "'"), uesc_char)) }
                else if is_esc { Some(unescape_e_str(inner)) } else { None };
            let logical_lower = decoded_owned.as_deref().unwrap_or(inner).to_ascii_lowercase();
            let is_arrow = saw_json_arrow; saw_json_arrow = false;
            let was_lang_name = saw_do_lang;
            let was_fn_body = !was_lang_name && saw_fn_as;
            let was_exec_start = !was_lang_name && saw_execute;
            let was_dyn_exec = !was_lang_name && exec_dyn;
            let was_exec_body = !was_lang_name && (saw_do || was_exec_start || was_fn_body || (was_dyn_exec && !exec_dyn_secret));
            if was_lang_name { saw_do_lang = false; } else { saw_do = false; saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; }
            just_saw_exec_lit = false; exec_cast_expect = false; exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None; saw_exec_cast_kw = false;
            if was_fn_body { saw_fn_as = false; saw_create_fn = false; }
            if was_dyn_exec && exec_dyn_secret {
                out.push_str("[REDACTED_SECRET]");
            } else if was_exec_body && !active {
                let decoded_body = decoded_owned.unwrap_or_else(|| inner.replace("''", "'"));
                let mut redact_whole = false;
                if was_exec_start || was_dyn_exec {
                    push_exec_tail(&mut exec_concat_tail, &decoded_body);
                    let mentions = sql_mentions_secret(&decoded_body) || sql_mentions_secret(&exec_concat_tail);
                    if was_dyn_exec {
                        if mentions {
                            exec_dyn_secret = true;
                            redact_whole = true;
                        }
                    } else {
                        just_saw_exec_lit = true;
                        last_exec_secret = mentions;
                    }
                }
                if redact_whole {
                    out.push_str("[REDACTED_SECRET]");
                } else {
                    let (mut red, _) = redact_sql_depth(&decoded_body, depth + 1);
                    if was_dyn_exec { red = redact_pii_text(&red); }
                    if is_esc { out.push_str(&escape_e_str(&red)); } else { out.push_str(&red.replace('\'', "''")); }
                }
            } else if set_cfg_stack.last().is_some_and(|&(st, d)| st == 1 && paren_depth >= d) {
                emit_pii_or_raw(&mut out, inner, decoded_owned.as_deref(), is_esc);
                if is_secret_key(&logical_lower) && let Some(top) = set_cfg_stack.last_mut() { top.0 = 2; }
            } else if kv_frames.last().is_some_and(|f| paren_depth >= f.depth && f.arg_idx % 2 == 0) {
                emit_pii_or_raw(&mut out, inner, decoded_owned.as_deref(), is_esc);
                if let Some(top) = kv_frames.last_mut() { top.key_is_secret |= is_secret_key(&logical_lower); }
            } else if active { out.push_str("[REDACTED_SECRET]"); }
            else {
                emit_pii_or_raw(&mut out, inner, decoded_owned.as_deref(), is_esc);
                if is_arrow && is_secret_json_key(&logical_lower) { last_ident = "secret".into(); }
                else if sql[i..].trim_start().starts_with("=>") { last_ident = logical_lower; }
            }
            if has_close { out.push('\''); }
            if let Some(suf) = uesc_suffix { out.push_str(suf); }
        } else if b == b'$' {
            if let Some(tag_len) = parse_dollar_tag(&bytes[i..]) {
                let tag = &sql[i..i + tag_len]; out.push_str(tag); i += tag_len; let cs = i;
                let (end, adv) = sql[i..].find(tag).map_or((bytes.len(), 0), |rel| (i + rel, tag_len));
                let inner = &sql[cs..end]; let is_arrow = saw_json_arrow; saw_json_arrow = false;
                let was_fn_body = saw_fn_as;
                let was_exec_start = saw_execute;
                let was_dyn_exec = exec_dyn;
                let was_exec_body = saw_do || was_exec_start || was_fn_body || (was_dyn_exec && !exec_dyn_secret);
                saw_do = false; saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; saw_do_lang = false;
                just_saw_exec_lit = false; exec_cast_expect = false; exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None; saw_exec_cast_kw = false;
                if was_fn_body { saw_fn_as = false; saw_create_fn = false; }
                if was_dyn_exec && exec_dyn_secret {
                    out.push_str("[REDACTED_SECRET]");
                } else if was_exec_body && !active {
                    let mut redact_whole = false;
                    if was_exec_start || was_dyn_exec {
                        push_exec_tail(&mut exec_concat_tail, inner);
                        let mentions = sql_mentions_secret(inner) || sql_mentions_secret(&exec_concat_tail);
                        if was_dyn_exec {
                            if mentions {
                                exec_dyn_secret = true;
                                redact_whole = true;
                            }
                        } else {
                            just_saw_exec_lit = true;
                            last_exec_secret = mentions;
                        }
                    }
                    if redact_whole {
                        out.push_str("[REDACTED_SECRET]");
                    } else {
                        let mut red = redact_sql_depth(inner, depth + 1).0;
                        if was_dyn_exec { red = redact_pii_text(&red); }
                        out.push_str(&red);
                    }
                } else if set_cfg_stack.last().is_some_and(|&(st, d)| st == 1 && paren_depth >= d) {
                    out.push_str(&redact_pii_text(inner));
                    if is_secret_key(&inner.to_ascii_lowercase()) && let Some(top) = set_cfg_stack.last_mut() { top.0 = 2; }
                } else if kv_frames.last().is_some_and(|f| paren_depth >= f.depth && f.arg_idx % 2 == 0) {
                    out.push_str(&redact_pii_text(inner));
                    if let Some(top) = kv_frames.last_mut() { top.key_is_secret |= is_secret_key(&inner.to_ascii_lowercase()); }
                } else if active { out.push_str("[REDACTED_SECRET]"); }
                else {
                    out.push_str(&redact_pii_text(inner));
                    if is_arrow && is_secret_json_key(&inner.to_ascii_lowercase()) { last_ident = "secret".into(); }
                }
                if adv > 0 { out.push_str(tag); i = end + adv; } else { break; }
            } else {
                let s = i; i += 1; saw_json_arrow = false;
                just_saw_exec_lit = false; exec_cast_expect = false; exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None; saw_exec_cast_kw = false;
                while i < bytes.len() && bytes[i].is_ascii_digit() { i += 1; }
                out.push_str(&sql[s..i]);
                if i > s + 1 && (active || (exec_dyn && exec_dyn_secret)) && let Ok(n) = sql[s + 1..i].parse::<usize>() { secret_params.push(n); }
            }
        } else if is_ident_start(b) {
            let s = i; i += 1; while i < bytes.len() && is_ident_char(bytes[i]) { i += 1; }
            let word = &sql[s..i]; out.push_str(word); let lower = word.to_ascii_lowercase();
            pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false; saw_json_arrow = false;
            let keep_do_for_lang = saw_do && lower == "language";
            let consume_lang_name = saw_do_lang;
            let was_saw_execute = saw_execute;
            let was_saw_execute_dot = saw_execute_dot;
            let prev_saw_create = saw_create;
            let prev_saw_create_or = saw_create_or;
            saw_create = false;
            saw_create_or = false;
            saw_do_lang = keep_do_for_lang;
            saw_execute = false;
            saw_execute_schema = false;
            saw_execute_dot = false;
            saw_exec_cast_kw = false;
            if !keep_do_for_lang && !consume_lang_name { saw_do = false; }
            let prev_just_exec = just_saw_exec_lit;
            let prev_exec_cast_expect = exec_cast_expect;
            let prev_exec_cast_ident = exec_cast_after_ident;
            just_saw_exec_lit = false;
            exec_cast_expect = false;
            exec_cast_after_ident = false;
            if prev_exec_cast_expect || (prev_exec_cast_ident && lower == "varying") {
                just_saw_exec_lit = true;
                exec_cast_after_ident = true;
            } else {
                exec_cast_saw_dot = false;
                exec_cast_typmod_depth = None;
            }
            if was_saw_execute || was_saw_execute_dot {
                if is_exec_dyn_fn(&lower) || (was_saw_execute && lower == "select") {
                    exec_dyn = true;
                } else if was_saw_execute && lower == "cast" {
                    saw_exec_cast_kw = true;
                } else if was_saw_execute && lower == "pg_catalog" {
                    saw_execute_schema = true;
                } else if was_saw_execute && matches!(lower.as_str(), "function" | "procedure") {
                    exec_dyn = false;
                    exec_dyn_secret = false;
                    last_exec_secret = false;
                    exec_concat_tail.clear();
                }
            }
            match lower.as_str() {
                "create" => { saw_create = true; saw_create_or = false; saw_create_fn = false; saw_fn_as = false; }
                "or" if prev_saw_create => { saw_create = true; saw_create_or = true; }
                "replace" if prev_saw_create_or => { saw_create = true; }
                "function" | "procedure" if prev_saw_create && !was_saw_execute => { saw_create_fn = true; saw_fn_as = false; }
                "as" if saw_create_fn && paren_depth == 0 => { saw_fn_as = true; }
                "as" if prev_just_exec && exec_cast_parens.last() == Some(&paren_depth) => {
                    exec_cast_expect = true;
                    exec_cast_saw_dot = false;
                    exec_cast_typmod_depth = None;
                }
                "using" if prev_just_exec || exec_dyn => {
                    exec_dyn = true;
                    exec_dyn_secret |= last_exec_secret;
                }
                "insert" => {
                    saw_insert = true; saw_update = false; saw_update_set = false; saw_update_set_lhs = false;
                    saw_do = false; saw_execute = false; in_insert_from = false;
                    pending_cols.clear(); insert_cols.clear(); values_cols = None; select_cols = None;
                }
                "update" => {
                    saw_insert = false; saw_update = true; saw_update_set = false; saw_update_set_lhs = false;
                    saw_do = false; saw_execute = false; in_insert_from = false;
                    pending_cols.clear(); insert_cols.clear(); values_cols = None; select_cols = None;
                }
                "nothing" => { saw_do = false; }
                "set" if saw_update => { saw_update_set = true; saw_update_set_lhs = true; pending_cols.clear(); values_cols = None; }
                "where" if saw_update_set && paren_depth == 0 => { saw_update_set = false; saw_update_set_lhs = false; saw_update = false; pending_cols.clear(); values_cols = None; }
                "values" if !pending_cols.is_empty() => { values_cols = Some((std::mem::take(&mut pending_cols), 0, true)); saw_insert = false; last_ident.clear(); }
                "select" => {
                    if saw_insert && !in_insert_from && (!pending_cols.is_empty() || !insert_cols.is_empty()) && paren_depth <= 1 {
                        if !pending_cols.is_empty() { insert_cols = std::mem::take(&mut pending_cols); }
                        select_cols = Some((insert_cols.clone(), 0, paren_depth)); last_ident.clear();
                    }
                    if let Some(top) = secret_rhs_frames.last_mut() && paren_depth == top.0 { top.1 = true; }
                }
                "union" | "intersect" | "except" => {
                    if saw_insert && paren_depth == 0 { in_insert_from = false; select_cols = None; }
                    if let Some(top) = secret_rhs_frames.last_mut() && paren_depth == top.0 { top.1 = true; }
                }
                "from" | "where" | "group" | "having" | "order" | "limit" | "offset" | "returning" => {
                    if let Some((_, _, sd)) = select_cols && paren_depth == sd {
                        select_cols = None;
                        if lower == "returning" { saw_insert = false; insert_cols.clear(); } else if paren_depth == 0 { in_insert_from = true; }
                    }
                    if let Some((_, _, false)) = values_cols && paren_depth == 1 { values_cols = None; }
                    if let Some(top) = secret_rhs_frames.last_mut() && paren_depth == top.0 { top.1 = false; }
                }
                "case" => { case_stack.push((paren_depth, active, false)); }
                "when" => { if let Some(top) = case_stack.last_mut() && paren_depth == top.0 { top.2 = false; } }
                "then" | "else" => { if let Some(top) = case_stack.last_mut() && paren_depth == top.0 { top.2 = true; } }
                "end" => { if case_stack.last().is_some_and(|&(d, _, _)| d == paren_depth) { case_stack.pop(); } }
                "do" => { saw_do = true; }
                "execute" => { saw_execute = true; }
                _ => dispatch_fn_ident(&lower, &mut pending_set_cfg, &mut pending_kv_fn, &mut pending_wrap_fn),
            }
            if capturing_cols && paren_depth == 1 { pending_cols.push(lower.clone()); }
            if !is_skip_ident(&lower) { last_ident = lower; }
        } else {
            if b == b'|' && bytes.get(i + 1) == Some(&b'|') {
                pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false;
                saw_json_arrow = false; saw_do = false; saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; saw_do_lang = false; saw_exec_cast_kw = false;
                if just_saw_exec_lit || exec_dyn {
                    exec_dyn = true;
                    exec_dyn_secret |= last_exec_secret;
                    just_saw_exec_lit = false;
                }
                exec_cast_expect = false; exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None;
                out.push_str("||");
                i += 2;
                continue;
            }
            if b == b':' && bytes.get(i + 1) == Some(&b':') {
                pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false;
                saw_json_arrow = false; saw_do = false; saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; saw_do_lang = false; saw_exec_cast_kw = false;
                exec_cast_expect = just_saw_exec_lit;
                just_saw_exec_lit = false;
                exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None;
                out.push_str("::");
                i += 2;
                continue;
            }
            if !b.is_ascii_whitespace() && b != b'(' { pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false; }
            if !b.is_ascii_whitespace() { saw_json_arrow = false; saw_do = false; saw_do_lang = false; saw_execute_dot = false; }
            if !b.is_ascii_whitespace() && b != b'(' { saw_execute = false; saw_exec_cast_kw = false; }
            if !b.is_ascii_whitespace() && b != b'.' { saw_execute_schema = false; }
            let keep_exec_cast = b.is_ascii_whitespace()
                || (b == b'.' && exec_cast_after_ident && !exec_cast_saw_dot)
                || (b == b'(' && exec_cast_after_ident && exec_cast_typmod_depth.is_none())
                || (exec_cast_typmod_depth.is_some() && (b.is_ascii_digit() || b == b',' || b == b')'));
            if !keep_exec_cast && b != b')' {
                just_saw_exec_lit = false;
                exec_cast_expect = false;
                exec_cast_after_ident = false;
                exec_cast_saw_dot = false;
                exec_cast_typmod_depth = None;
            } else if !b.is_ascii_whitespace() && b != b'.' && b != b'(' && b != b')' && exec_cast_typmod_depth.is_none() {
                exec_cast_expect = false;
                exec_cast_after_ident = false;
                exec_cast_saw_dot = false;
            }
            match b {
                b'.' => {
                    if saw_execute_schema {
                        saw_execute_schema = false;
                        saw_execute_dot = true;
                    } else if exec_cast_after_ident && !exec_cast_saw_dot {
                        exec_cast_after_ident = false;
                        exec_cast_saw_dot = true;
                        exec_cast_expect = true;
                        just_saw_exec_lit = false;
                    }
                }
                b'(' => {
                    paren_depth += 1;
                    if saw_exec_cast_kw {
                        saw_exec_cast_kw = false;
                        pending_wrap_fn = false;
                        exec_cast_parens.push(paren_depth);
                        saw_execute = true;
                    } else if exec_cast_after_ident && exec_cast_typmod_depth.is_none() {
                        exec_cast_typmod_depth = Some(paren_depth);
                        exec_cast_after_ident = false;
                    } else if pending_set_cfg { pending_set_cfg = false; set_cfg_stack.push((1, paren_depth)); }
                    else if pending_kv_fn { pending_kv_fn = false; kv_frames.push(KvFrame { depth: paren_depth, arg_idx: 0, key_is_secret: false }); }
                    else if pending_wrap_fn {
                        pending_wrap_fn = false;
                        if active { secret_fn_depths.push(paren_depth); }
                    } else if saw_update_set && !saw_update_set_lhs && is_secret_key(&last_ident) && values_cols.is_none() {
                        secret_rhs_frames.push((paren_depth, true));
                    } else if ((saw_insert && select_cols.is_none() && values_cols.is_none()) || (saw_update_set && saw_update_set_lhs))
                        && paren_depth == 1 && pending_cols.is_empty()
                    { capturing_cols = true; }
                }
                b'=' => {
                    if saw_update_set && paren_depth == 0 {
                        saw_update_set_lhs = false;
                        if !pending_cols.is_empty() { values_cols = Some((std::mem::take(&mut pending_cols), 0, false)); last_ident.clear(); }
                    }
                }
                b')' => {
                    if exec_cast_typmod_depth == Some(paren_depth) {
                        exec_cast_typmod_depth = None;
                    } else if exec_cast_typmod_depth.is_none() {
                        exec_cast_expect = false;
                        exec_cast_after_ident = false;
                        exec_cast_saw_dot = false;
                        if exec_cast_parens.last() == Some(&paren_depth) {
                            exec_cast_parens.pop();
                        }
                    }
                    if capturing_cols && paren_depth == 1 { capturing_cols = false; }
                    if paren_depth == 1 {
                        match values_cols.as_mut() {
                            Some((_, idx, true)) => *idx = 0,
                            Some((_, _, false)) => values_cols = None,
                            None => {}
                        }
                    }
                    if let Some((_, _, sd)) = select_cols && paren_depth == sd { select_cols = None; }
                    if set_cfg_stack.last().is_some_and(|&(_, d)| d == paren_depth) { set_cfg_stack.pop(); }
                    if kv_frames.last().is_some_and(|f| f.depth == paren_depth) { kv_frames.pop(); }
                    if secret_fn_depths.last().is_some_and(|&d| d == paren_depth) { secret_fn_depths.pop(); }
                    if secret_rhs_frames.last().is_some_and(|&(d, _)| d == paren_depth) { secret_rhs_frames.pop(); }
                    paren_depth = paren_depth.saturating_sub(1);
                    let keep = values_cols.is_none() && is_secret_key(&last_ident)
                        && bytes[i + 1..].iter().find(|b| !b.is_ascii_whitespace()).is_some_and(|&c| matches!(c, b'=' | b'!' | b'<' | b'>' | b'l' | b'L' | b'i' | b'I'));
                    if !keep && secret_fn_depths.is_empty() { last_ident.clear(); }
                }
                b',' => {
                    if let Some((_, idx, _)) = values_cols.as_mut() && paren_depth == 1 { *idx += 1; }
                    if let Some((_, idx, sd)) = select_cols.as_mut() && paren_depth == *sd { *idx += 1; }
                    if let Some(top) = kv_frames.last_mut() && paren_depth == top.depth {
                        top.arg_idx += 1; if top.arg_idx % 2 == 0 { top.key_is_secret = false; } last_ident.clear();
                    } else if let Some(top) = set_cfg_stack.last_mut() && paren_depth == top.1 {
                        top.0 = match top.0 { 2 => 3, _ => 0 };
                    } else if secret_fn_depths.last().is_none_or(|&d| paren_depth < d) {
                        if saw_update_set && paren_depth == 0 { saw_update_set_lhs = true; }
                        last_ident.clear();
                    }
                }
                b';' => {
                    last_ident.clear(); saw_insert = false; saw_update = false; saw_update_set = false; saw_update_set_lhs = false;
                    capturing_cols = false; in_insert_from = false; saw_do = false; saw_execute = false; saw_execute_schema = false; saw_execute_dot = false; saw_do_lang = false; saw_json_arrow = false;
                    exec_dyn = false; exec_dyn_secret = false; just_saw_exec_lit = false; last_exec_secret = false; exec_concat_tail.clear();
                    exec_cast_expect = false; exec_cast_after_ident = false; exec_cast_saw_dot = false; exec_cast_typmod_depth = None; saw_exec_cast_kw = false; exec_cast_parens.clear();
                    saw_create = false; saw_create_or = false; saw_create_fn = false; saw_fn_as = false;
                    pending_cols.clear(); insert_cols.clear(); values_cols = None; select_cols = None;
                    set_cfg_stack.clear(); kv_frames.clear(); secret_fn_depths.clear(); secret_rhs_frames.clear(); case_stack.clear();
                    pending_set_cfg = false; pending_kv_fn = false; pending_wrap_fn = false;
                }
                _ => {}
            }
            if let Some(ch) = sql[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
        }
    }
    (out, secret_params)
}

fn is_exec_dyn_fn(lower: &str) -> bool {
    matches!(
        lower,
        "format"
            | "concat"
            | "concat_ws"
            | "quote_literal"
            | "quote_nullable"
            | "replace"
            | "translate"
            | "overlay"
            | "regexp_replace"
            | "chr"
            | "convert_from"
            | "decode"
            | "lpad"
            | "rpad"
            | "repeat"
            | "substr"
            | "substring"
            | "left"
            | "right"
            | "btrim"
            | "trim"
            | "lower"
            | "upper"
            | "array_to_string"
            | "string_agg"
    )
}

fn dispatch_fn_ident(lower: &str, set_cfg: &mut bool, kv_fn: &mut bool, wrap_fn: &mut bool) {
    match lower {
        "set_config" => *set_cfg = true,
        "json_build_object" | "jsonb_build_object" | "hstore" => *kv_fn = true,
        _ if is_wrap_skip_fn(lower) => *wrap_fn = true,
        _ => {}
    }
}

fn is_secret_json_key(s: &str) -> bool {
    s.trim_matches(['{', '}']).split(',').any(|p| is_secret_key(p.trim().trim_matches('"')))
}

fn is_wrap_skip_fn(lower: &str) -> bool {
    matches!(
        lower,
        "lower" | "upper" | "trim" | "btrim" | "ltrim" | "rtrim" | "md5" | "sha224" | "sha256"
            | "sha384" | "sha512" | "coalesce" | "nullif" | "cast" | "pgp_sym_encrypt"
            | "pgp_sym_decrypt" | "pgp_pub_encrypt" | "pgp_pub_decrypt" | "crypt" | "gen_salt"
            | "concat" | "concat_ws" | "encode" | "decode" | "convert_to" | "convert_from"
            | "digest" | "encrypt" | "decrypt" | "substr" | "substring" | "left" | "right"
            | "replace" | "format"
    )
}

fn is_skip_ident(lower: &str) -> bool {
    matches!(lower, "like" | "ilike" | "not" | "is" | "by" | "to" | "with" | "set") || is_wrap_skip_fn(lower)
}

fn emit_pii_or_raw(out: &mut String, raw: &str, decoded: Option<&str>, is_esc: bool) {
    if let Some(dec) = decoded {
        let red = redact_pii_text(dec);
        if red != dec {
            if is_esc { out.push_str(&escape_e_str(&red)); } else { out.push_str(&red.replace('\'', "''")); }
        } else { out.push_str(raw); }
    } else { out.push_str(&redact_pii_text(raw)); }
}

fn parse_uescape(sql: &str, start: usize) -> Option<(usize, char)> {
    let bytes = sql.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
    if !bytes.get(i..i + 7).is_some_and(|s| s.eq_ignore_ascii_case(b"uescape")) { return None; }
    i += 7;
    if bytes.get(i).is_some_and(|&c| is_ident_char(c)) { return None; }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
    if bytes.get(i) != Some(&b'\'') { return None; }
    i += 1;
    let ch = sql[i..].chars().next()?;
    i += ch.len_utf8();
    if bytes.get(i) != Some(&b'\'') { return None; }
    Some((i + 1, ch))
}

fn decode_pg_unicode_escapes(s: &str, esc: char) -> String {
    let chars: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (String::with_capacity(s.len()), 0usize);
    let hex_n = |start: usize, n: usize| -> Option<u32> {
        let sl = chars.get(start..start + n)?;
        if !sl.iter().all(char::is_ascii_hexdigit) { return None; }
        let slice: String = sl.iter().collect();
        u32::from_str_radix(&slice, 16).ok()
    };
    while i < chars.len() {
        if chars[i] == esc {
            if chars.get(i + 1) == Some(&esc) { out.push(esc); i += 2; continue; }
            if chars.get(i + 1) == Some(&'+') && let Some(code) = hex_n(i + 2, 6).and_then(char::from_u32) {
                out.push(code); i += 8; continue;
            }
            if let Some(u1) = hex_n(i + 1, 4) {
                if (0xD800..=0xDBFF).contains(&u1) && chars.get(i + 5) == Some(&esc)
                    && let Some(u2) = hex_n(i + 6, 4).filter(|v| (0xDC00..=0xDFFF).contains(v))
                    && let Some(ch) = char::from_u32(0x10000 + ((u1 - 0xD800) << 10) + (u2 - 0xDC00))
                { out.push(ch); i += 10; continue; }
                if let Some(ch) = char::from_u32(u1) { out.push(ch); i += 5; continue; }
            }
        }
        out.push(chars[i]); i += 1;
    }
    out
}

fn unescape_e_str(s: &str) -> String {
    let bytes = s.as_bytes();
    let (mut out, mut raw, mut i) = (String::with_capacity(s.len()), Vec::<u8>::new(), 0usize);
    let flush = |o: &mut String, r: &mut Vec<u8>| { if !r.is_empty() { o.push_str(&String::from_utf8_lossy(r)); r.clear(); } };
    let hex_n = |p: usize, n: usize| -> Option<u32> {
        let sl = bytes.get(p..p + n)?;
        if !sl.iter().all(u8::is_ascii_hexdigit) { return None; }
        u32::from_str_radix(std::str::from_utf8(sl).ok()?, 16).ok()
    };
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'b' | b'f' | b'n' | b'r' | b't' => {
                    flush(&mut out, &mut raw);
                    out.push(match bytes[i] { b'b' => '\u{08}', b'f' => '\u{0C}', b'n' => '\n', b'r' => '\r', _ => '\t' });
                    i += 1;
                }
                b'x' => {
                    i += 1; let (mut v, mut n) = (0u8, 0);
                    while n < 2 && let Some(&d) = bytes.get(i).filter(|b| b.is_ascii_hexdigit()) {
                        v = (v << 4) | (d as char).to_digit(16).unwrap_or(0) as u8; i += 1; n += 1;
                    }
                    if n > 0 { raw.push(v); } else { flush(&mut out, &mut raw); out.push('x'); }
                }
                b'0'..=b'7' => {
                    let (mut v, mut n) = (0u32, 0);
                    while n < 3 && let Some(&d) = bytes.get(i).filter(|b| (b'0'..=b'7').contains(b)) {
                        v = (v << 3) | u32::from(d - b'0'); i += 1; n += 1;
                    }
                    raw.push((v & 0xff) as u8);
                }
                b'u' => {
                    flush(&mut out, &mut raw);
                    if let Some(u1) = hex_n(i + 1, 4) {
                        if (0xD800..=0xDBFF).contains(&u1) && bytes.get(i + 5..i + 7) == Some(b"\\u")
                            && let Some(u2) = hex_n(i + 7, 4).filter(|v| (0xDC00..=0xDFFF).contains(v))
                            && let Some(ch) = char::from_u32(0x10000 + ((u1 - 0xD800) << 10) + (u2 - 0xDC00))
                        { out.push(ch); i += 11; continue; }
                        if let Some(ch) = char::from_u32(u1) { out.push(ch); i += 5; continue; }
                    }
                    out.push('u'); i += 1;
                }
                b'U' => {
                    flush(&mut out, &mut raw);
                    if let Some(ch) = hex_n(i + 1, 8).and_then(char::from_u32) { out.push(ch); i += 9; continue; }
                    out.push('U'); i += 1;
                }
                _ => { flush(&mut out, &mut raw); if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } }
            }
        } else if bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
            flush(&mut out, &mut raw); out.push('\''); i += 2;
        } else {
            flush(&mut out, &mut raw);
            if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
        }
    }
    flush(&mut out, &mut raw); out
}

fn escape_e_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"), '\'' => out.push_str("\\'"), '\u{08}' => out.push_str("\\b"), '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"), '\r' => out.push_str("\\r"), '\t' => out.push_str("\\t"), o => out.push(o),
        }
    }
    out
}

/// Scrub emails, SSNs, and credit-card-like digit runs from a plain text value.
pub fn redact_pii_text(input: &str) -> String { redact_credit_cards(&redact_ssns(&redact_emails(input))) }

fn is_ident_start(b: u8) -> bool { b.is_ascii_alphabetic() || b == b'_' }
fn is_ident_char(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn is_secret_key(ident: &str) -> bool {
    matches!(
        ident,
        "password" | "passwd" | "pwd" | "passphrase" | "secret" | "token" | "apikey" | "api_key"
            | "access_key" | "access_token" | "refresh_token" | "session_token" | "secret_key"
            | "private_key" | "auth_token" | "client_secret" | "bearer" | "authorization" | "auth"
            | "cookie" | "credential" | "credentials" | "pin" | "hmac" | "signature" | "signing_key"
            | "encryption_key" | "master_key" | "dsn" | "conninfo" | "connection" | "connection_string"
            | "conn_str" | "ssn" | "credit_card" | "card_number" | "cvv"
    ) || ident.split(['_', '.']).any(|s| matches!(s, "password" | "passwd" | "passphrase" | "secret" | "token" | "pwd" | "apikey" | "authorization" | "credential" | "credentials" | "connection" | "conninfo" | "dsn" | "ssn" | "cvv"))
      || ident.rsplit('.').next().is_some_and(|t| t != ident && is_secret_key(t))
}

fn parse_dollar_tag(bytes: &[u8]) -> Option<usize> {
    if bytes.first() != Some(&b'$') { return None; }
    if bytes.get(1) == Some(&b'$') { return Some(2); }
    if !is_ident_start(*bytes.get(1)?) { return None; }
    let mut k = 2usize;
    while k < bytes.len() {
        if bytes[k] == b'$' { return Some(k + 1); }
        if !is_ident_char(bytes[k]) { return None; }
        k += 1;
    }
    None
}

fn redact_emails(s: &str) -> String {
    let is_local = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-');
    let is_dom = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        if is_local(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_local(bytes[i]) { i += 1; }
            if i < bytes.len() && bytes[i] == b'@' && i > start {
                let (dom_start, mut j) = (i + 1, i + 1);
                while j < bytes.len() && is_dom(bytes[j]) { j += 1; }
                let parts: Vec<&str> = s[dom_start..j].split('.').collect();
                let valid = parts.len() >= 2
                    && parts.last().is_some_and(|t| t.len() >= 2 && t.bytes().all(|b| b.is_ascii_alphabetic()))
                    && parts.iter().all(|p| !p.is_empty() && !p.starts_with('-') && !p.ends_with('-'));
                if valid { out.push_str("[REDACTED_EMAIL]"); i = j; continue; }
            }
            out.push_str(&s[start..i]);
        } else if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

fn redact_ssns(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit() && (bytes[i - 1] != b'-' || i >= 2 && bytes[i - 2].is_ascii_alphabetic());
        let next_ok = i + 11 >= bytes.len() || (!bytes[i + 11].is_ascii_digit() && bytes[i + 11] != b'-');
        if prev_ok && next_ok && i + 11 <= bytes.len() && bytes[i..i + 3].iter().all(u8::is_ascii_digit)
            && bytes[i + 3] == b'-' && bytes[i + 4..i + 6].iter().all(u8::is_ascii_digit)
            && bytes[i + 6] == b'-' && bytes[i + 7..i + 11].iter().all(u8::is_ascii_digit)
        { out.push_str("[REDACTED_SSN]"); i += 11; continue; }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

fn redact_credit_cards(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        if (i == 0 || !bytes[i - 1].is_ascii_digit()) && bytes[i].is_ascii_digit() {
            let (mut j, mut digits, mut last_sep) = (i, 0usize, false);
            while j < bytes.len() {
                if bytes[j].is_ascii_digit() { digits += 1; last_sep = false; j += 1; }
                else if (bytes[j] == b'-' || bytes[j] == b' ') && !last_sep && bytes.get(j + 1).is_some_and(u8::is_ascii_digit) { last_sep = true; j += 1; }
                else { break; }
            }
            if (13..=19).contains(&digits) && (j >= bytes.len() || !bytes[j].is_ascii_digit()) { out.push_str("[REDACTED_CC]"); i = j; continue; }
        }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

#[cfg(test)]
#[path = "capsule_tests.rs"]
mod tests;
