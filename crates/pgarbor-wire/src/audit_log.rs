// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Append-only, tamper-evident SHA-256 hash-chained JSONL audit log.
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

/// Maximum permitted length in bytes of one serialized JSONL audit record.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

struct FileLock<'a>(&'a File);

impl<'a> FileLock<'a> {
    fn exclusive(file: &'a File) -> Result<Self> {
        file.lock()
            .map(|()| Self(file))
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot lock audit log: {err}")))
    }

    fn shared(file: &'a File) -> Result<Self> {
        file.lock_shared()
            .map(|()| Self(file))
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot lock audit log: {err}")))
    }
}

impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Genesis `prev_hash` for the first record (`seq = 1`) in a fresh audit chain.
pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Payload fields supplied when appending an audit event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditEvent {
    pub event: String,
    pub user: String,
    pub database: String,
    pub branch: String,
    pub client: String,
    pub detail: String,
}

/// Complete persisted JSONL audit record with sequence number, timestamp, and hash link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditRecord {
    pub seq: u64,
    pub ts_unix_ms: u64,
    pub event: String,
    pub user: String,
    pub database: String,
    pub branch: String,
    pub client: String,
    pub detail: String,
    pub prev_hash: String,
    pub hash: String,
}

/// Outcome of verifying an audit log file with [`verify_chain`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub records: u64,
    pub valid: bool,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
    pub head_hash: String,
    pub error: Option<String>,
}

struct AuditLogInner {
    file: File,
    next_seq: u64,
    prev_hash: String,
    last_len: u64,
}

/// Thread-safe append-only audit log writer (created with mode `0600` on Unix).
pub struct AuditLog {
    path: PathBuf,
    inner: Mutex<AuditLogInner>,
}

impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLog").field("path", &self.path).finish()
    }
}

impl AuditLog {
    /// Open or create an audit log file, enforcing mode `0600` on Unix and resuming from the tail
    /// hash after verifying any existing chain.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts
            .open(&path)
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot open audit log: {err}")))?;
        let meta = file
            .metadata()
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?;
        if !meta.is_file() {
            return Err(PgError::new(SqlState::IO_ERROR, "audit log path must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot chmod audit log to 0600: {err}")))?;
        }
        let (report, last_len) = {
            let _lock = FileLock::exclusive(&file)?;
            let len = file
                .metadata()
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?
                .len();
            (verify_chain_file(&file)?, len)
        };
        if !report.valid {
            return Err(PgError::new(
                SqlState::DATA_CORRUPTED,
                format!(
                    "audit log integrity check failed: {}",
                    report.error.as_deref().unwrap_or("corrupted chain")
                ),
            ));
        }
        let next_seq = report.last_seq.unwrap_or(0).checked_add(1).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow")
        })?;
        Ok(Self {
            path,
            inner: Mutex::new(AuditLogInner {
                file,
                next_seq,
                prev_hash: report.head_hash,
                last_len,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append a new hash-chained record, flush it, and advance the in-memory chain tip.
    pub fn append(&self, event: AuditEvent) -> Result<AuditRecord> {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.append_at(ts_unix_ms, event)
    }

    /// Append a record with an explicit Unix timestamp in milliseconds.
    pub fn append_at(&self, ts_unix_ms: u64, event: AuditEvent) -> Result<AuditRecord> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let AuditLogInner { file, next_seq: cur_next_seq, prev_hash: cur_prev_hash, last_len } = &mut *inner;
        let (seq, prev_hash, hash) = {
            let _lock = FileLock::exclusive(file)?;
            let current_len = file
                .metadata()
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot inspect audit log: {err}")))?
                .len();
            if current_len != *last_len {
                let report = verify_chain_file(file)?;
                if !report.valid {
                    return Err(PgError::new(
                        SqlState::DATA_CORRUPTED,
                        format!(
                            "audit log integrity check failed: {}",
                            report.error.as_deref().unwrap_or("corrupted chain")
                        ),
                    ));
                }
                *cur_next_seq = report.last_seq.unwrap_or(0).checked_add(1).ok_or_else(|| {
                    PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow")
                })?;
                *cur_prev_hash = report.head_hash;
                *last_len = current_len;
            }
            let seq = *cur_next_seq;
            let next_seq = seq.checked_add(1).ok_or_else(|| {
                PgError::new(SqlState::INTERNAL_ERROR, "audit log sequence overflow")
            })?;
            let prev_hash = cur_prev_hash.clone();
            let without_hash = canonical_without_hash(seq, ts_unix_ms, &event, &prev_hash);
            let hash = compute_hash(&prev_hash, &without_hash);
            let mut line = String::with_capacity(without_hash.len() + hash.len() + 12);
            line.push_str(&without_hash[..without_hash.len() - 1]);
            let _ = writeln!(line, ",\"hash\":\"{hash}\"}}");
            let mut out = &*file;
            out.write_all(line.as_bytes())
                .and_then(|()| out.flush())
                .and_then(|()| out.sync_data())
                .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot append audit log: {err}")))?;
            *cur_next_seq = next_seq;
            *cur_prev_hash = hash.clone();
            *last_len = current_len.saturating_add(line.len() as u64);
            (seq, prev_hash, hash)
        };
        Ok(AuditRecord {
            seq,
            ts_unix_ms,
            event: event.event,
            user: event.user,
            database: event.database,
            branch: event.branch,
            client: event.client,
            detail: event.detail,
            prev_hash,
            hash,
        })
    }
}

/// Verify the SHA-256 hash chain, sequence continuity, canonical JSON formatting, and completeness
/// of an audit log file by streaming line-by-line with a bounded per-line buffer.
pub fn verify_chain(path: impl AsRef<Path>) -> Result<VerifyReport> {
    let file = File::open(path.as_ref())
        .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot read audit log: {err}")))?;
    let _lock = FileLock::shared(&file)?;
    verify_chain_file(&file)
}

fn verify_chain_file(mut file: &File) -> Result<VerifyReport> {
    file.seek(SeekFrom::Start(0))
        .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot seek audit log: {err}")))?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut expected_seq: u64 = 1;
    let mut expected_prev = GENESIS_PREV_HASH.to_owned();
    let mut first_seq = None;
    let mut last_seq = None;
    let mut count: u64 = 0;

    loop {
        line_buf.clear();
        let read = (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line_buf)
            .map_err(|err| PgError::new(SqlState::IO_ERROR, format!("cannot read audit log: {err}")))?;
        if read == 0 {
            break;
        }
        let line_no = count.saturating_add(1);
        if line_buf.len() > MAX_LINE_BYTES && !line_buf.ends_with(b"\n") {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: record exceeds {MAX_LINE_BYTES} byte limit"),
            ));
        }
        if !line_buf.ends_with(b"\n") {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                "truncated audit log: missing trailing newline".into(),
            ));
        }
        let raw_line = &line_buf[..line_buf.len() - 1];
        if raw_line.len() > MAX_LINE_BYTES {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: record exceeds {MAX_LINE_BYTES} byte limit"),
            ));
        }
        let line = match std::str::from_utf8(raw_line) {
            Ok(s) => s,
            Err(err) => {
                return Ok(invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: audit log is not valid UTF-8: {err}"),
                ));
            }
        };
        if line.is_empty() || line.ends_with('\r') {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: empty or non-LF terminated record"),
            ));
        }
        let rec = match parse_record(line) {
            Ok(rec) => rec,
            Err(msg) => {
                return Ok(invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: {msg}"),
                ));
            }
        };
        if rec.seq != expected_seq {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: expected seq {expected_seq}, found {}", rec.seq),
            ));
        }
        if rec.prev_hash != expected_prev {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: prev_hash mismatch"),
            ));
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
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: hash mismatch"),
            ));
        }
        let mut expected_line = String::with_capacity(without_hash.len() + expected_hash.len() + 10);
        expected_line.push_str(&without_hash[..without_hash.len() - 1]);
        let _ = write!(expected_line, ",\"hash\":\"{expected_hash}\"}}");
        if line != expected_line {
            return Ok(invalid_report(
                count,
                first_seq,
                last_seq,
                expected_prev,
                format!("line {line_no}: non-canonical JSON record"),
            ));
        }
        if first_seq.is_none() {
            first_seq = Some(rec.seq);
        }
        last_seq = Some(rec.seq);
        count = count.saturating_add(1);
        expected_seq = match expected_seq.checked_add(1) {
            Some(next) => next,
            None => {
                return Ok(invalid_report(
                    count,
                    first_seq,
                    last_seq,
                    expected_prev,
                    format!("line {line_no}: sequence overflow"),
                ));
            }
        };
        expected_prev = rec.hash;
    }

    Ok(VerifyReport {
        records: count,
        valid: true,
        first_seq,
        last_seq,
        head_hash: expected_prev,
        error: None,
    })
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

fn compute_hash(prev_hash: &str, canonical_without_hash: &str) -> String {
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

fn canonical_without_hash(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(name: &str, detail: &str) -> AuditEvent {
        AuditEvent {
            event: name.into(),
            user: "postgres".into(),
            database: "postgres".into(),
            branch: "main".into(),
            client: "127.0.0.1:54321".into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn chain_creation_permissions_and_restart_resume() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");

        {
            let log = AuditLog::open(&path).expect("open fresh");
            let r1 = log
                .append_at(1000, sample_event("server_start", "pid=10\n\"quoted\"\\é"))
                .expect("append 1");
            assert_eq!(r1.seq, 1);
            assert_eq!(r1.prev_hash, GENESIS_PREV_HASH);
            let r2 = log
                .append_at(1001, sample_event("auth_ok", "method=scram"))
                .expect("append 2");
            assert_eq!(r2.seq, 2);
            assert_eq!(r2.prev_hash, r1.hash);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let r3 = {
            let log = AuditLog::open(&path).expect("reopen");
            log.append_at(1002, sample_event("server_stop", "signal=15"))
                .expect("append 3")
        };
        assert_eq!(r3.seq, 3);

        let report = verify_chain(&path).expect("verify");
        assert!(report.valid, "{report:?}");
        assert_eq!(report.records, 3);
        assert_eq!(report.first_seq, Some(1));
        assert_eq!(report.last_seq, Some(3));
        assert_eq!(report.head_hash, r3.hash);
    }

    #[test]
    fn verify_chain_detects_edit_delete_reorder_insert_and_truncate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let log = AuditLog::open(&path).expect("open");
        log.append_at(100, sample_event("e1", "d1")).expect("r1");
        log.append_at(200, sample_event("e2", "d2")).expect("r2");
        log.append_at(300, sample_event("e3", "d3")).expect("r3");
        let orig = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = orig.lines().collect();
        assert_eq!(lines.len(), 3);

        // Edit middle record.
        let edited = orig.replace("d2", "dx");
        std::fs::write(&path, edited).expect("write edited");
        assert!(!verify_chain(&path).expect("verify edited").valid);
        assert!(AuditLog::open(&path).is_err(), "refuse resuming tampered log");

        // Delete middle record.
        let deleted = format!("{}\n{}\n", lines[0], lines[2]);
        std::fs::write(&path, deleted).expect("write deleted");
        assert!(!verify_chain(&path).expect("verify deleted").valid);

        // Delete first record.
        let deleted_first = format!("{}\n{}\n", lines[1], lines[2]);
        std::fs::write(&path, deleted_first).expect("write deleted first");
        assert!(!verify_chain(&path).expect("verify deleted first").valid);

        // Reorder records.
        let reordered = format!("{}\n{}\n{}\n", lines[0], lines[2], lines[1]);
        std::fs::write(&path, reordered).expect("write reordered");
        assert!(!verify_chain(&path).expect("verify reordered").valid);

        // Duplicate/insert record.
        let inserted = format!("{}\n{}\n{}\n{}\n", lines[0], lines[1], lines[1], lines[2]);
        std::fs::write(&path, inserted).expect("write inserted");
        assert!(!verify_chain(&path).expect("verify inserted").valid);

        // Truncate trailing bytes.
        let truncated = &orig[..orig.len() - 5];
        std::fs::write(&path, truncated).expect("write truncated");
        assert!(!verify_chain(&path).expect("verify truncated").valid);

        // Missing trailing newline only.
        std::fs::write(&path, orig.trim_end_matches('\n')).expect("write no nl");
        assert!(!verify_chain(&path).expect("verify no nl").valid);
    }

    #[test]
    fn verify_chain_rejects_oversized_line_and_append_checks_seq_overflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.jsonl");
        let oversized = "x".repeat(MAX_LINE_BYTES + 16);
        std::fs::write(&path, format!("{oversized}\n")).expect("write big");
        let report = verify_chain(&path).expect("verify big");
        assert!(!report.valid);
        assert!(report.error.as_deref().unwrap_or("").contains("byte limit"));

        let ovf_path = dir.path().join("ovf.jsonl");
        let log = AuditLog::open(&ovf_path).expect("open ovf");
        log.inner.lock().unwrap().next_seq = u64::MAX;
        assert!(log.append_at(1, sample_event("e", "d")).is_err());
        assert_eq!(std::fs::metadata(&ovf_path).expect("meta").len(), 0);
    }

    #[test]
    fn interleaved_appends_from_multiple_handles_preserve_valid_chain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("multi.jsonl");
        let log_a = AuditLog::open(&path).expect("open a");
        let log_b = AuditLog::open(&path).expect("open b");

        let r1 = log_a.append_at(10, sample_event("a1", "first")).expect("a1");
        let r2 = log_b.append_at(11, sample_event("b1", "second")).expect("b1");
        let r3 = log_a.append_at(12, sample_event("a2", "third")).expect("a2");
        let r4 = log_b.append_at(13, sample_event("b2", "fourth")).expect("b2");

        assert_eq!((r1.seq, r2.seq, r3.seq, r4.seq), (1, 2, 3, 4));
        assert_eq!(r2.prev_hash, r1.hash);
        assert_eq!(r3.prev_hash, r2.hash);
        assert_eq!(r4.prev_hash, r3.hash);

        let report = verify_chain(&path).expect("verify");
        assert!(report.valid, "{report:?}");
        assert_eq!(report.records, 4);
        assert_eq!(report.head_hash, r4.hash);

        #[cfg(unix)]
        {
            let target = dir.path().join("target.jsonl");
            std::fs::write(&target, "").expect("create target");
            let link = dir.path().join("link.jsonl");
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            assert!(AuditLog::open(&link).is_err(), "symlink audit log must be rejected");
        }
    }
}
