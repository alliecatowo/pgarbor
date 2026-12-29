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

#[path = "capsule_redact.rs"]
mod redact;
pub use redact::{redact_pii_text, redact_sql_literals};
use redact::redact_sql_inner;
#[cfg(test)]
use redact::{decode_pg_unicode_escapes, redact_sql_depth, unescape_e_str, MAX_REDACT_DEPTH};

#[cfg(test)]
#[path = "capsule_tests.rs"]
mod tests;
