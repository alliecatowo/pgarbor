//! Portable single-file JSONL Time-Capsule workload recorder, deterministic PII
//! redactor, and exact-order replay verifier (`Pillar 3`).
//!
//! Schema per line: `seq`, `ts_unix_ms`, `session_id`, `branch`, `sql`, `params`,
//! `row_count`, `sqlstate`, `duration_us`, `sha256_rows`.
//! Zero extra dependencies: reuses `sha2::Sha256` and a strict embedded JSON codec.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

/// Current capsule JSONL record schema version.
pub const CAPSULE_FORMAT_VERSION: u32 = 1;
/// Hard upper bound on a single JSONL line read from disk (16 MiB).
pub const MAX_CAPSULE_LINE_LEN: usize = 16 * 1024 * 1024;

/// A single recorded SQL execution event in a Time-Capsule JSONL stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapsuleEvent {
    pub seq: u64,
    pub ts_unix_ms: u64,
    pub session_id: String,
    pub branch: String,
    pub sql: String,
    pub params: Vec<String>,
    pub row_count: u64,
    pub sqlstate: Option<String>,
    pub duration_us: u64,
    pub sha256_rows: String,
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
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 { out.push(','); }
            push_json_str(&mut out, p);
        }
        out.push(']');
        push_kv_u64(&mut out, "row_count", self.row_count, false);
        out.push_str(",\"sqlstate\":");
        match &self.sqlstate {
            Some(code) => push_json_str(&mut out, code),
            None => out.push_str("null"),
        }
        push_kv_u64(&mut out, "duration_us", self.duration_us, false);
        push_kv_str(&mut out, "sha256_rows", &self.sha256_rows, false);
        out.push('}');
        out
    }

    /// Decode a single JSONL line into a [`CapsuleEvent`].
    pub fn from_json_line(line: &str) -> Result<Self> {
        let mut cur = JsonCursor { src: line.as_bytes(), pos: 0 };
        let map = cur.parse_object()?;
        if cur.peek().is_some() {
            return Err(PgError::corruption("trailing bytes in capsule JSONL record"));
        }
        let params = match map.get("params") {
            Some(JsonVal::Arr(items)) => items.clone(),
            _ => return Err(PgError::corruption("capsule field \"params\" must be a string array")),
        };
        let sqlstate = match map.get("sqlstate") {
            Some(JsonVal::Null) => None,
            Some(JsonVal::Str(s)) => Some(s.clone()),
            _ => return Err(PgError::corruption("capsule field \"sqlstate\" must be string or null")),
        };
        Ok(Self {
            seq: req_u64(&map, "seq")?,
            ts_unix_ms: req_u64(&map, "ts_unix_ms")?,
            session_id: req_str(&map, "session_id")?,
            branch: req_str(&map, "branch")?,
            sql: req_str(&map, "sql")?,
            params,
            row_count: req_u64(&map, "row_count")?,
            sqlstate,
            duration_us: req_u64(&map, "duration_us")?,
            sha256_rows: req_str(&map, "sha256_rows")?,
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

    /// Assign the next monotonic `seq`, optionally redact PII, append JSONL, and return it.
    pub fn record_event(&mut self, mut event: CapsuleEvent) -> Result<CapsuleEvent> {
        event.seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.redact { event = event.redacted(); }
        self.write_line(&event.to_json_line())?;
        Ok(event)
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush().map_err(|e| PgError::io("could not flush capsule writer", &e))
    }

    pub fn events_written(&self) -> u64 { self.events_written }
    pub fn into_inner(self) -> W { self.writer }

    fn write_line(&mut self, line: &str) -> Result<()> {
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .map_err(|e| PgError::io("could not write capsule event", &e))?;
        self.events_written += 1;
        Ok(())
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
pub struct ReplayMismatch {
    pub seq: u64,
    pub branch: String,
    pub sql: String,
    pub kind: MismatchKind,
    pub expected: String,
    pub actual: String,
}

/// Aggregate result of replaying a capsule stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplayReport {
    pub total: u64,
    pub matched: u64,
    pub sqlstate_mismatches: u64,
    pub row_count_mismatches: u64,
    pub hash_mismatches: u64,
    pub mismatches: Vec<ReplayMismatch>,
}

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
pub fn replay_capsule<F>(events: &[CapsuleEvent], mut exec: F) -> ReplayReport
where
    F: FnMut(&CapsuleEvent) -> ReplayOutcome,
{
    let mut report = ReplayReport::default();
    for event in events {
        report.total += 1;
        let actual = exec(event);
        let mut diverged = false;
        let mut record = |kind: MismatchKind, expected: String, actual: String| {
            match kind {
                MismatchKind::SqlState => report.sqlstate_mismatches += 1,
                MismatchKind::RowCount => report.row_count_mismatches += 1,
                MismatchKind::RowHash => report.hash_mismatches += 1,
            }
            report.mismatches.push(ReplayMismatch {
                seq: event.seq, branch: event.branch.clone(), sql: event.sql.clone(), kind, expected, actual,
            });
            diverged = true;
        };
        if actual.sqlstate != event.sqlstate {
            record(
                MismatchKind::SqlState,
                event.sqlstate.clone().unwrap_or_else(|| "OK".into()),
                actual.sqlstate.unwrap_or_else(|| "OK".into()),
            );
        }
        if actual.row_count != event.row_count {
            record(MismatchKind::RowCount, event.row_count.to_string(), actual.row_count.to_string());
        }
        if actual.sha256_rows != event.sha256_rows {
            record(MismatchKind::RowHash, event.sha256_rows.clone(), actual.sha256_rows);
        }
        if !diverged { report.matched += 1; }
    }
    report
}

/// Read a capsule JSONL file from disk and replay it through `exec`.
pub fn replay_capsule_file<F>(path: impl AsRef<Path>, exec: F) -> Result<ReplayReport>
where
    F: FnMut(&CapsuleEvent) -> ReplayOutcome,
{
    Ok(replay_capsule(&read_capsule_file(path)?, exec))
}

/// Deterministically redact PII inside SQL string literals while preserving SQL structure.
/// Masks secret/password/token literals (`[REDACTED_SECRET]`), emails (`[REDACTED_EMAIL]`),
/// SSNs (`[REDACTED_SSN]`), and credit-card-like digit runs (`[REDACTED_CC]`).
pub fn redact_sql_literals(sql: &str) -> String { redact_sql_inner(sql).0 }

fn redact_sql_inner(sql: &str) -> (String, Vec<usize>) {
    let bytes = sql.as_bytes();
    let (mut out, mut secret_params) = (String::with_capacity(sql.len()), Vec::new());
    let (mut i, mut last_ident, mut pending_cols, mut values_cols) = (0usize, String::new(), Vec::<String>::new(), None::<(Vec<String>, usize, bool)>);
    let (mut saw_insert, mut saw_update, mut saw_update_set, mut capturing_cols, mut paren_depth) = (false, false, false, false, 0usize);
    let (mut set_cfg_arg, mut set_cfg_depth) = (0u8, 0usize);
    let active_secret = |last: &str, vc: &Option<(Vec<String>, usize, bool)>, sc: u8| -> bool {
        sc == 3 || is_secret_key(last) || vc.as_ref().and_then(|(c, idx, _)| c.get(*idx)).is_some_and(|n| is_secret_key(n))
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let s = i; while i < bytes.len() && bytes[i] != b'\n' { i += 1; } out.push_str(&sql[s..i]);
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let s = i; i += 2; let mut d = 1usize;
            while i < bytes.len() && d > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') { d += 1; i += 2; }
                else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') { d -= 1; i += 2; }
                else { i += 1; }
            }
            out.push_str(&sql[s..i]);
        } else if b == b'"' {
            let s = i; i += 1;
            while i < bytes.len() { if bytes[i] == b'"' { i += 1; if bytes.get(i) == Some(&b'"') { i += 1; continue; } break; } i += 1; }
            let raw = &sql[s..i]; out.push_str(raw);
            last_ident = raw.trim_matches('"').to_ascii_lowercase();
            if capturing_cols && paren_depth == 1 { pending_cols.push(last_ident.clone()); }
        } else if ((b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !is_ident_char(bytes[i - 1]))) || b == b'\'' {
            let is_esc = b != b'\'';
            if is_esc { out.push(b as char); i += 1; }
            out.push('\''); i += 1; let cs = i;
            while i < bytes.len() {
                if is_esc && bytes[i] == b'\\' && i + 1 < bytes.len() { i += 2; continue; }
                if bytes[i] == b'\'' { if bytes.get(i + 1) == Some(&b'\'') { i += 2; continue; } break; }
                i += 1;
            }
            let inner = &sql[cs..i];
            if set_cfg_arg == 1 && paren_depth == set_cfg_depth {
                out.push_str(&redact_pii_text(inner));
                set_cfg_arg = if is_secret_key(&inner.to_ascii_lowercase()) { 2 } else { 0 };
            } else if active_secret(&last_ident, &values_cols, set_cfg_arg) {
                out.push_str("[REDACTED_SECRET]");
            } else { out.push_str(&redact_pii_text(inner)); }
            if i < bytes.len() { out.push('\''); i += 1; }
        } else if b == b'$' {
            if let Some(tag_len) = parse_dollar_tag(&bytes[i..]) {
                let tag = &sql[i..i + tag_len]; out.push_str(tag); i += tag_len; let cs = i;
                let (end, adv) = sql[i..].find(tag).map_or((bytes.len(), 0), |rel| (i + rel, tag_len));
                let inner = &sql[cs..end];
                if set_cfg_arg == 1 && paren_depth == set_cfg_depth {
                    out.push_str(&redact_pii_text(inner));
                    set_cfg_arg = if is_secret_key(&inner.to_ascii_lowercase()) { 2 } else { 0 };
                } else if active_secret(&last_ident, &values_cols, set_cfg_arg) { out.push_str("[REDACTED_SECRET]"); }
                else { out.push_str(&redact_pii_text(inner)); }
                if adv > 0 { out.push_str(tag); i = end + adv; } else { break; }
            } else {
                let s = i; i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() { i += 1; }
                out.push_str(&sql[s..i]);
                if i > s + 1 && active_secret(&last_ident, &values_cols, set_cfg_arg)
                    && let Ok(n) = sql[s + 1..i].parse::<usize>()
                { secret_params.push(n); }
            }
        } else if is_ident_start(b) {
            let s = i; i += 1; while i < bytes.len() && is_ident_char(bytes[i]) { i += 1; }
            let word = &sql[s..i]; out.push_str(word); let lower = word.to_ascii_lowercase();
            if lower == "insert" { saw_insert = true; saw_update = false; saw_update_set = false; pending_cols.clear(); values_cols = None; }
            else if lower == "update" { saw_insert = false; saw_update = true; saw_update_set = false; pending_cols.clear(); values_cols = None; }
            else if lower == "set" && saw_update { saw_update_set = true; pending_cols.clear(); values_cols = None; }
            else if lower == "where" && saw_update_set { saw_update_set = false; saw_update = false; pending_cols.clear(); values_cols = None; }
            else if lower == "values" && !pending_cols.is_empty() { values_cols = Some((std::mem::take(&mut pending_cols), 0, true)); saw_insert = false; last_ident.clear(); }
            else if lower == "set_config" { set_cfg_arg = 1; set_cfg_depth = paren_depth + 1; }
            if capturing_cols && paren_depth == 1 { pending_cols.push(lower.clone()); }
            if !matches!(lower.as_str(), "like" | "ilike" | "not" | "is" | "by" | "to" | "with" | "set" | "lower" | "upper" | "trim" | "btrim" | "md5" | "sha256" | "coalesce" | "cast" | "pgp_sym_encrypt") {
                last_ident = lower;
            }
        } else {
            match b {
                b'(' => { paren_depth += 1; if (saw_insert || saw_update_set) && paren_depth == 1 && pending_cols.is_empty() { capturing_cols = true; } }
                b'=' => {
                    if saw_update_set && paren_depth == 0 && !pending_cols.is_empty() {
                        values_cols = Some((std::mem::take(&mut pending_cols), 0, false));
                        last_ident.clear();
                    }
                }
                b')' => {
                    if capturing_cols && paren_depth == 1 { capturing_cols = false; }
                    if paren_depth == 1 {
                        match values_cols.as_mut() {
                            Some((_, idx, true)) => *idx = 0,
                            Some((_, _, false)) => values_cols = None,
                            None => {}
                        }
                    }
                    if set_cfg_arg != 0 && paren_depth == set_cfg_depth { set_cfg_arg = 0; set_cfg_depth = 0; }
                    paren_depth = paren_depth.saturating_sub(1);
                    let keep = values_cols.is_none() && is_secret_key(&last_ident)
                        && bytes[i + 1..].iter().find(|b| !b.is_ascii_whitespace()).is_some_and(|&c| matches!(c, b'=' | b'!' | b'<' | b'>' | b'l' | b'L' | b'i' | b'I'));
                    if !keep { last_ident.clear(); }
                }
                b',' => {
                    if let Some((_, idx, _)) = values_cols.as_mut() && paren_depth == 1 { *idx += 1; }
                    if set_cfg_arg != 0 && paren_depth == set_cfg_depth {
                        set_cfg_arg = match set_cfg_arg { 2 => 3, _ => 0 };
                    } else { last_ident.clear(); }
                }
                b';' => {
                    last_ident.clear(); saw_insert = false; saw_update = false; saw_update_set = false;
                    capturing_cols = false; pending_cols.clear(); values_cols = None; set_cfg_arg = 0; set_cfg_depth = 0;
                }
                _ => {}
            }
            if let Some(ch) = sql[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
        }
    }
    (out, secret_params)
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
            | "encryption_key" | "master_key" | "dsn" | "conninfo" | "ssn" | "credit_card" | "card_number" | "cvv"
    ) || ident.split(['_', '.']).any(|s| matches!(s, "password" | "passwd" | "passphrase" | "secret" | "token" | "pwd" | "apikey" | "authorization" | "credential" | "credentials" | "ssn" | "cvv"))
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
                let dom = &s[dom_start..j];
                let parts: Vec<&str> = dom.split('.').collect();
                let valid = parts.len() >= 2
                    && parts.last().is_some_and(|t| t.len() >= 2 && t.bytes().all(|b| b.is_ascii_alphabetic()))
                    && parts.iter().all(|p| !p.is_empty() && !p.starts_with('-') && !p.ends_with('-'));
                if valid { out.push_str("[REDACTED_EMAIL]"); i = j; continue; }
            }
            out.push_str(&s[start..i]);
        } else if let Some(ch) = s[i..].chars().next() {
            out.push(ch); i += ch.len_utf8();
        } else { break; }
    }
    out
}

fn redact_ssns(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit() && (bytes[i - 1] != b'-' || i >= 2 && bytes[i - 2].is_ascii_alphabetic());
        let next_ok = i + 11 >= bytes.len() || (!bytes[i + 11].is_ascii_digit() && bytes[i + 11] != b'-');
        if prev_ok && next_ok && i + 11 <= bytes.len()
            && bytes[i..i + 3].iter().all(u8::is_ascii_digit) && bytes[i + 3] == b'-'
            && bytes[i + 4..i + 6].iter().all(u8::is_ascii_digit) && bytes[i + 6] == b'-'
            && bytes[i + 7..i + 11].iter().all(u8::is_ascii_digit)
        {
            out.push_str("[REDACTED_SSN]"); i += 11; continue;
        }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

fn redact_credit_cards(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
        if prev_ok && bytes[i].is_ascii_digit() {
            let (mut j, mut digits, mut last_sep) = (i, 0usize, false);
            while j < bytes.len() {
                if bytes[j].is_ascii_digit() { digits += 1; last_sep = false; j += 1; }
                else if (bytes[j] == b'-' || bytes[j] == b' ') && !last_sep
                    && bytes.get(j + 1).is_some_and(u8::is_ascii_digit)
                { last_sep = true; j += 1; }
                else { break; }
            }
            if (13..=19).contains(&digits) && (j >= bytes.len() || !bytes[j].is_ascii_digit()) {
                out.push_str("[REDACTED_CC]"); i = j; continue;
            }
        }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn push_kv_str(out: &mut String, key: &str, val: &str, first: bool) {
    if !first { out.push(','); }
    push_json_str(out, key); out.push(':'); push_json_str(out, val);
}

pub(crate) fn push_kv_u64(out: &mut String, key: &str, val: u64, first: bool) {
    if !first { out.push(','); }
    push_json_str(out, key); out.push(':'); out.push_str(&val.to_string());
}

#[derive(Clone, Debug)]
enum JsonVal { U64(u64), Str(String), Arr(Vec<String>), Null }

struct JsonCursor<'a> { src: &'a [u8], pos: usize }

impl<'a> JsonCursor<'a> {
    fn peek(&mut self) -> Option<u8> {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() { self.pos += 1; }
        self.src.get(self.pos).copied()
    }
    fn eat(&mut self, expected: u8) -> Result<()> {
        if self.peek() != Some(expected) {
            return Err(PgError::corruption(format!("capsule JSON expected '{}'", expected as char)));
        }
        self.pos += 1;
        Ok(())
    }
    fn parse_str(&mut self) -> Result<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.src.get(self.pos).copied()
                        .ok_or_else(|| PgError::corruption("unterminated JSON escape"))?;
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
                            let parse_h4 = |p: usize| -> Result<u16> {
                                let end = p.checked_add(4).filter(|&e| e <= self.src.len()).ok_or_else(|| PgError::corruption("truncated \\uXXXX escape"))?;
                                let hex = std::str::from_utf8(&self.src[p..end]).map_err(|_| PgError::corruption("bad \\uXXXX escape"))?;
                                u16::from_str_radix(hex, 16).map_err(|_| PgError::corruption("bad \\uXXXX hex"))
                            };
                            let u1 = parse_h4(self.pos)?;
                            self.pos += 4;
                            let code = if (0xD800..=0xDBFF).contains(&u1) {
                                if self.src.get(self.pos..self.pos + 2) != Some(b"\\u") { return Err(PgError::corruption("lone high surrogate")); }
                                self.pos += 2;
                                let u2 = parse_h4(self.pos)?;
                                if !(0xDC00..=0xDFFF).contains(&u2) { return Err(PgError::corruption("invalid low surrogate")); }
                                self.pos += 4;
                                0x10000 + (((u1 - 0xD800) as u32) << 10) + ((u2 - 0xDC00) as u32)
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
                    out.push_str(std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| PgError::corruption("invalid UTF-8 in JSON string"))?);
                }
            }
        }
        Err(PgError::corruption("unterminated JSON string"))
    }
    fn parse_val(&mut self) -> Result<JsonVal> {
        match self.peek() {
            Some(b'"') => Ok(JsonVal::Str(self.parse_str()?)),
            Some(b'[') => {
                self.pos += 1;
                let mut items = Vec::new();
                if self.peek() != Some(b']') {
                    loop {
                        items.push(self.parse_str()?);
                        if self.peek() == Some(b',') { self.pos += 1; } else { break; }
                    }
                }
                self.eat(b']')?;
                Ok(JsonVal::Arr(items))
            }
            Some(b'n') if self.src.get(self.pos..self.pos + 4) == Some(b"null") => {
                self.pos += 4;
                Ok(JsonVal::Null)
            }
            Some(d) if d.is_ascii_digit() => {
                let start = self.pos;
                while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() { self.pos += 1; }
                let text = std::str::from_utf8(&self.src[start..self.pos])
                    .map_err(|_| PgError::corruption("bad integer"))?;
                Ok(JsonVal::U64(text.parse::<u64>()
                    .map_err(|_| PgError::corruption("capsule integer out of u64 range"))?))
            }
            _ => Err(PgError::corruption("unexpected token in capsule JSON")),
        }
    }
    fn parse_object(&mut self) -> Result<BTreeMap<String, JsonVal>> {
        self.eat(b'{')?;
        let mut map = BTreeMap::new();
        if self.peek() != Some(b'}') {
            loop {
                let key = self.parse_str()?;
                self.eat(b':')?;
                let val = self.parse_val()?;
                if map.insert(key, val).is_some() {
                    return Err(PgError::corruption("duplicate key in capsule JSON"));
                }
                if self.peek() == Some(b',') { self.pos += 1; } else { break; }
            }
        }
        self.eat(b'}')?;
        Ok(map)
    }
}

fn req_u64(map: &BTreeMap<String, JsonVal>, key: &str) -> Result<u64> {
    match map.get(key) {
        Some(JsonVal::U64(v)) => Ok(*v),
        _ => Err(PgError::corruption(format!("capsule record missing or bad u64 \"{key}\""))),
    }
}

fn req_str(map: &BTreeMap<String, JsonVal>, key: &str) -> Result<String> {
    match map.get(key) {
        Some(JsonVal::Str(s)) => Ok(s.clone()),
        _ => Err(PgError::corruption(format!("capsule record missing or bad string \"{key}\""))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(seq: u64, sql: &str, rows: &[Vec<String>], sqlstate: Option<&str>) -> CapsuleEvent {
        CapsuleEvent {
            seq, ts_unix_ms: 1_700_000_000_000 + seq, session_id: "sess-1".into(),
            branch: "main".into(), sql: sql.into(), params: vec![],
            row_count: rows.len() as u64, sqlstate: sqlstate.map(str::to_string),
            duration_us: 42, sha256_rows: hash_rows(rows),
        }
    }

    #[test]
    fn capsule_jsonl_roundtrip_and_escaping() {
        let mut buf = Vec::new();
        let mut writer = CapsuleWriter::new(&mut buf, false);
        let rows = vec![vec!["line1\nline2".into(), "quote\"here".into()]];
        let mut ev1 = sample_event(0, "SELECT 'a\\b', \"c\td\";", &rows, None);
        ev1.params = vec!["p1".into(), "p\n2".into()];
        let ev2 = sample_event(0, "INSERT INTO x VALUES (1)", &[], Some("23505"));
        let w1 = writer.record_event(ev1).unwrap();
        let w2 = writer.record_event(ev2).unwrap();
        writer.flush().unwrap();
        assert_eq!((w1.seq, w2.seq, writer.events_written()), (1, 2, 2));
        assert_eq!(read_capsule(buf.as_slice()).unwrap(), vec![w1, w2]);
    }

    #[test]
    fn capsule_file_roundtrip_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cap.jsonl");
        let mut writer = CapsuleWriter::create(&path, true).unwrap();
        let mut ev = sample_event(
            0,
            "INSERT INTO users(email, ssn, card) VALUES ('alice@example.com', '123-45-6789', '4111-1111-1111-1111')",
            &[], None,
        );
        ev.params = vec!["bob@corp.org".into(), "987-65-4321".into()];
        writer.record_event(ev).unwrap();
        writer.flush().unwrap();
        let events = read_capsule_file(&path).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].sql.contains("[REDACTED_EMAIL]") && events[0].sql.contains("[REDACTED_SECRET]"));
        assert!(events[0].sql.contains("[REDACTED_CC]") && !events[0].sql.contains("alice@example.com") && !events[0].sql.contains("123-45-6789"));
        assert_eq!(events[0].params, vec!["[REDACTED_EMAIL]", "[REDACTED_SSN]"]);
    }

    #[test]
    fn redact_preserves_sql_structure_and_masks_secrets() {
        let sql = "ALTER ROLE app WITH PASSWORD 'supersecret'; -- keep 'a@b.co'\n\
                   UPDATE cfg SET api_token = 'tok_123456', email = 'user.name+1@sub.domain.io', \
                   note = 'SSN 123-45-6789 card 4111 2222 3333 4444', code = 'abc''def' \
                   WHERE id = 42 AND \"secret_col\" = $$top-secret$$";
        let r = redact_sql_literals(sql);
        assert!(r.contains("WITH PASSWORD '[REDACTED_SECRET]';") && r.contains("-- keep 'a@b.co'"));
        assert!(r.contains("SET api_token = '[REDACTED_SECRET]'") && r.contains("email = '[REDACTED_EMAIL]'"));
        assert!(r.contains("note = 'SSN [REDACTED_SSN] card [REDACTED_CC]'") && r.contains("code = 'abc''def'"));
        assert!(r.contains("WHERE id = 42") && r.contains("\"secret_col\" = $$[REDACTED_SECRET]$$"));
        assert!(!r.contains("supersecret") && !r.contains("tok_123456") && !r.contains("top-secret"));
    }

    #[test]
    fn redact_escape_string_and_non_pii_numbers() {
        let r = redact_sql_literals("SELECT E'email=\\'' || 'test@example.com', 123-45-6789, 'order-12345'");
        assert!(r.contains("'[REDACTED_EMAIL]'") && r.contains("123-45-6789") && r.contains("'order-12345'"));
    }

    #[test]
    fn replay_capsule_order_and_divergence_detection() {
        let (r1, r2) = (vec![vec!["ok".into()]], vec![vec!["a".into()], vec!["b".into()]]);
        let events = vec![
            sample_event(1, "SELECT 1", &r1, None),
            sample_event(2, "SELECT 2", &r2, None),
            sample_event(3, "SELECT 3", &[], Some("22012")),
            sample_event(4, "SELECT 4", &r1, None),
        ];
        let mut seen = Vec::new();
        let report = replay_capsule(&events, |ev| {
            seen.push(ev.seq);
            match ev.seq {
                1 => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&r1) },
                2 => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&r1) },
                3 => ReplayOutcome { row_count: 0, sqlstate: Some("42601".into()), sha256_rows: hash_rows(&[]) },
                _ => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&[vec!["x".into()]]) },
            }
        });
        assert_eq!(seen, vec![1, 2, 3, 4]);
        assert_eq!((report.total, report.matched), (4, 1));
        assert_eq!((report.sqlstate_mismatches, report.row_count_mismatches, report.hash_mismatches), (1, 1, 2));
        assert!(!report.is_clean());
        let json = report.to_json();
        assert!(json.contains("\"sqlstate_mismatches\":1") && json.contains("\"hash_mismatches\":2"));
    }

    #[test]
    fn hash_rows_is_length_prefixed() {
        assert_ne!(hash_rows(&[vec!["ab".into(), "c".into()]]), hash_rows(&[vec!["a".into(), "bc".into()]]));
    }

    #[test]
    fn redact_extended_patterns_surrogates_and_line_cap() {
        let mut ev = sample_event(1, "INSERT INTO u (name, password) VALUES ('a', $1)", &[], None);
        ev.params = vec!["s3cr3t!".into()];
        assert_eq!(ev.redacted().params, vec!["[REDACTED_SECRET]"]);
        assert!(redact_sql_literals("INSERT INTO u (id, password) VALUES (1, 'hunter2')").contains("'[REDACTED_SECRET]'"));
        assert!(redact_sql_literals("SELECT set_config('app.api_key', 'k999', true)").contains("'[REDACTED_SECRET]'"));
        assert!(redact_sql_literals("SELECT set_config($$app.api_key$$, $$k999$$, true)").contains("$$[REDACTED_SECRET]$$"));
        assert!(redact_sql_literals("SELECT set_config(dynamic_key, 'keep_val', true)").contains("'keep_val'"));
        assert!(redact_sql_literals("SELECT set_config('app.api_key', other_col, 'keep_flag')").contains("'keep_flag'"));
        assert!(redact_sql_literals("UPDATE u SET (name, password) = ('alice', 'alice@example.com-pw')").contains("('alice', '[REDACTED_SECRET]')"));
        assert!(redact_sql_literals("UPDATE u SET password = 'alice@example.com-pw'").contains("'[REDACTED_SECRET]'"));
        assert!(redact_sql_literals("SELECT * FROM u WHERE lower(password) = 'abc'").contains("'[REDACTED_SECRET]'"));
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("secret.jsonl");
            drop(CapsuleWriter::create(&p, true).unwrap());
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o077, 0);
        }
        assert!(redact_pii_text("order-123-45-6789").contains("[REDACTED_SSN]"));
        assert_eq!(CapsuleEvent::from_json_line(&sample_event(1, "\u{1F600}", &[], None).to_json_line().replace('\u{1F600}', "\\uD83D\\uDE00")).unwrap().sql, "\u{1F600}");
        let big = vec![b'x'; MAX_CAPSULE_LINE_LEN + 100];
        assert_eq!(read_capsule(big.as_slice()).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }
}
