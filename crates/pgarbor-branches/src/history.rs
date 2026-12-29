//! Named snapshots, reset, and commit-history directory entries (BRANCH-06, §2 C2/C3/C7).
//! Lease BR-04.
//!
//! A named snapshot pins the branch's "postgres"-database root at a commit (cheap: 8 bytes in the
//! record). Reset replaces a branch's head roots with another committed root — destructive, so the
//! CLI requires confirmation/`--force`; this layer only offers the optional recovery snapshot.
//!
//! Commit history entries live under directory key prefix `b'H'` (protected by page checksums):
//! - Key (25 bytes): `b'H' | branch_id(16) | commit_seq(u64 BE)` so prefix scans iterate ascending
//!   by `commit_seq`.
//! - Value (LE): `version(u8 = 1) | time_us(u64) | data_root(u64) | extra_db_count(u32) |
//!   { db_oid(u32), root(u64) }*`.
//! - Timestamps advance monotonically per branch via `max(clock_us, prev_time_us + 1)`.
//! - Retention defaults: 24h window, 1 GiB cap, strict 10-minute floor (never trimmed by time,
//!   size, or disk pressure). Explicit `purge_history_before` bypasses the floor with a warning.
//!
//! Like `ops`, every function validates before writing and touches only the given directory view.

use crate::error;
use crate::record::{DatabaseRoot, POSTGRES_DATABASE_OID};
use pgarbor_common::{BranchId, CommitSeq, PageId, PgError, Result, SqlState};
use pgarbor_storage::gc::{
    DEFAULT_HISTORY_SIZE_BYTES, DEFAULT_HISTORY_WINDOW_US, HISTORY_FLOOR_US,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Directory key prefix for commit history entries.
pub const HISTORY_PREFIX: u8 = b'H';
/// Exact byte length of a history directory key (`b'H'` + 16-byte branch id + 8-byte BE seq).
pub const HISTORY_KEY_LEN: usize = 25;
/// Format version byte for encoded [`HistoryEntry`] values.
pub const HISTORY_ENTRY_VERSION: u8 = 1;
/// Bytes per `commit_seq` in LSN encoding (`commit_seq * 4096` until the redo log).
pub const LSN_BYTES_PER_COMMIT: u64 = 4096;
/// SQLSTATE 22007 `invalid_datetime_format`.
const INVALID_DATETIME_FORMAT: SqlState = SqlState(*b"22007");
/// Fixed bytes before `extra_databases` in a [`HistoryEntry`] value: version(1)+time(8)+root(8)+count(4).
const HISTORY_VALUE_HEADER_LEN: usize = 21;
/// One extra-database entry in a [`HistoryEntry`] value: oid(4)+root(8).
const HISTORY_DB_ENTRY_LEN: usize = 12;

/// One commit history entry stored under `(branch_id, commit_seq)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    pub branch: BranchId,
    pub commit_seq: CommitSeq,
    /// Monotonic Unix timestamp in microseconds: `max(clock_us, prev_time_us + 1)`.
    pub time_us: u64,
    /// Root of database OID 5 (`postgres`), or `PageId::NONE`.
    pub data_root: PageId,
    /// Extra logical database roots (`db_oid != 5`, sorted, unique).
    pub extra_databases: Vec<DatabaseRoot>,
}

/// Encode directory key `b'H' | branch_id(16) | commit_seq(u64 BE)`.
pub fn history_key(branch: &BranchId, commit_seq: CommitSeq) -> Vec<u8> {
    let mut k = Vec::with_capacity(HISTORY_KEY_LEN);
    k.push(HISTORY_PREFIX);
    k.extend_from_slice(&branch.0);
    k.extend_from_slice(&commit_seq.0.to_be_bytes());
    k
}

/// Prefix matching every history entry of `branch`.
pub fn history_branch_prefix(branch: &BranchId) -> Vec<u8> {
    let mut k = Vec::with_capacity(17);
    k.push(HISTORY_PREFIX);
    k.extend_from_slice(&branch.0);
    k
}

/// Decode a history directory key into `(branch_id, commit_seq)`.
pub fn decode_history_key(key: &[u8]) -> Result<(BranchId, CommitSeq)> {
    if key.len() != HISTORY_KEY_LEN || key.first() != Some(&HISTORY_PREFIX) {
        return Err(error::directory_corrupt(format!(
            "malformed history key of {} bytes",
            key.len()
        )));
    }
    let branch_bytes: [u8; 16] = key
        .get(1..17)
        .and_then(|s| <[u8; 16]>::try_from(s).ok())
        .ok_or_else(|| error::directory_corrupt("malformed history key branch id"))?;
    let seq_bytes: [u8; 8] = key
        .get(17..25)
        .and_then(|s| <[u8; 8]>::try_from(s).ok())
        .ok_or_else(|| error::directory_corrupt("malformed history key commit sequence"))?;
    Ok((BranchId(branch_bytes), CommitSeq(u64::from_be_bytes(seq_bytes))))
}

/// Convert a commit sequence to its current LSN representation (`commit_seq * 4096`).
pub fn commit_seq_to_lsn(seq: CommitSeq) -> u64 {
    seq.0.saturating_mul(LSN_BYTES_PER_COMMIT)
}

/// Convert an LSN (`0/1A2B3C` numeric form) to the corresponding commit sequence.
pub fn lsn_to_commit_seq(lsn: u64) -> CommitSeq {
    CommitSeq(lsn / LSN_BYTES_PER_COMMIT)
}

/// Parse a PostgreSQL-style `X/Y` hexadecimal LSN string into a `u64`.
pub fn parse_lsn(input: &str) -> Result<u64> {
    let s = input.trim();
    let (hi_s, lo_s) = s.split_once('/').ok_or_else(|| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        )
    })?;
    let hi = u32::from_str_radix(hi_s, 16).map_err(|_| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        )
    })?;
    let lo = u32::from_str_radix(lo_s, 16).map_err(|_| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type pg_lsn: \"{s}\""),
        )
    })?;
    Ok((u64::from(hi) << 32) | u64::from(lo))
}

/// Format an LSN as uppercase `X/Y` hexadecimal matching PostgreSQL `pg_lsn`.
pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn as u32)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days from Unix epoch (1970-01-01) for a Gregorian civil date (Howard Hinnant algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Convert Unix days back to `(year, month, day)` (Howard Hinnant algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

/// Format a Unix microsecond timestamp as RFC 3339 UTC with explicit `+00:00` offset.
pub fn format_unix_us_rfc3339(time_us: u64) -> String {
    let total_secs = (time_us / 1_000_000) as i64;
    let micros = time_us % 1_000_000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u64;
    let (y, m, d) = civil_from_days(days);
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}+00:00")
}

/// Parse an ISO-8601 / PostgreSQL timestamp requiring an explicit timezone offset
/// (`YYYY-MM-DD[ T]HH:MM:SS[.ffffff](Z|[+-]HH[:MM])`). Bare timestamps without an offset are
/// rejected with SQLSTATE `22007`.
pub fn parse_timestamp_with_offset(input: &str) -> Result<u64> {
    let s = input.trim();
    let bad = |detail: &str| {
        PgError::new(
            INVALID_DATETIME_FORMAT,
            format!("invalid timestamp with timezone offset: \"{s}\""),
        )
        .with_detail(detail.to_string())
    };
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return Err(bad("Expected YYYY-MM-DD HH:MM:SS[.ffffff](Z|+HH[:MM]|-HH[:MM])."));
    }
    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return Err(bad("Missing date/time separator."));
    }
    let parse_u32 = |range: std::ops::Range<usize>, msg: &str| -> Result<u32> {
        let part = s.get(range).ok_or_else(|| bad(msg))?;
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad(msg));
        }
        part.parse::<u32>().map_err(|_| bad(msg))
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' || bytes[16] != b':' {
        return Err(bad("Expected YYYY-MM-DD HH:MM:SS format."));
    }
    let year = i64::from(parse_u32(0..4, "Invalid year.")?);
    let month = parse_u32(5..7, "Invalid month.")?;
    let day = parse_u32(8..10, "Invalid day.")?;
    let hour = parse_u32(11..13, "Invalid hour.")?;
    let minute = parse_u32(14..16, "Invalid minute.")?;
    let second = parse_u32(17..19, "Invalid second.")?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(bad("Date out of range."));
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(bad("Time out of range."));
    }

    let mut pos = 19usize;
    let mut micros: u64 = 0;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac_len = pos - frac_start;
        if frac_len == 0 {
            return Err(bad("Empty fractional seconds."));
        }
        let mut digits = 0u64;
        let mut scale = 1_000_000u64;
        for &b in &bytes[frac_start..frac_start + frac_len.min(6)] {
            digits = digits * 10 + u64::from(b - b'0');
            scale /= 10;
        }
        micros = digits * scale;
    }

    let tz = s.get(pos..).ok_or_else(|| bad("Timezone offset is required."))?;
    let offset_secs: i64 = if tz == "Z" || tz == "z" {
        0
    } else if let Some(sign_byte) = tz.as_bytes().first().copied().filter(|&b| b == b'+' || b == b'-') {
        let rest = &tz[1..];
        let (oh, om) = if rest.len() == 2 && rest.bytes().all(|b| b.is_ascii_digit()) {
            let h = rest.parse::<i64>().map_err(|_| bad("Invalid timezone hour."))?;
            (h, 0i64)
        } else if rest.len() == 5 && rest.as_bytes()[2] == b':' {
            let h = rest[0..2].parse::<i64>().map_err(|_| bad("Invalid timezone hour."))?;
            let m = rest[3..5].parse::<i64>().map_err(|_| bad("Invalid timezone minute."))?;
            (h, m)
        } else if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit()) {
            let h = rest[0..2].parse::<i64>().map_err(|_| bad("Invalid timezone hour."))?;
            let m = rest[2..4].parse::<i64>().map_err(|_| bad("Invalid timezone minute."))?;
            (h, m)
        } else {
            return Err(bad("Invalid timezone offset format."));
        };
        if oh > 15 || om > 59 {
            return Err(bad("Timezone offset out of range."));
        }
        let mag = oh * 3600 + om * 60;
        if sign_byte == b'-' { -mag } else { mag }
    } else {
        return Err(bad("Timezone offset (Z, +HH:MM, or -HH:MM) is required."));
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)
        .and_then(|s| s.checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)))
        .ok_or_else(|| bad("Timestamp out of range."))?;
    let utc_secs = local_secs.checked_sub(offset_secs).ok_or_else(|| bad("Timestamp out of range."))?;
    if utc_secs < 0 {
        return Err(bad("Timestamp before Unix epoch is not supported."));
    }
    (utc_secs as u64)
        .checked_mul(1_000_000)
        .and_then(|u| u.checked_add(micros))
        .ok_or_else(|| bad("Timestamp out of range."))
}

impl HistoryEntry {
    /// Validate invariants enforced by both `encode_value` and `decode_key_value`.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let mut seen = HashSet::new();
        for d in &self.extra_databases {
            if d.db_oid == POSTGRES_DATABASE_OID || !seen.insert(d.db_oid) {
                return Err(format!("bad extra database oid {}", d.db_oid));
            }
        }
        Ok(())
    }

    /// Directory key for this entry.
    pub fn key(&self) -> Vec<u8> {
        history_key(&self.branch, self.commit_seq)
    }

    /// Encode value bytes (little-endian, no padding, no trailing bytes).
    pub fn encode_value(&self) -> Result<Vec<u8>> {
        if let Err(msg) = self.validate() {
            return Err(PgError::internal(format!("invalid history entry: {msg}")));
        }
        let count = u32::try_from(self.extra_databases.len())
            .map_err(|_| PgError::internal("invalid history entry: too many databases"))?;
        let mut out = Vec::with_capacity(
            HISTORY_VALUE_HEADER_LEN + self.extra_databases.len() * HISTORY_DB_ENTRY_LEN,
        );
        out.push(HISTORY_ENTRY_VERSION);
        out.extend_from_slice(&self.time_us.to_le_bytes());
        out.extend_from_slice(&self.data_root.0.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        for d in &self.extra_databases {
            out.extend_from_slice(&d.db_oid.to_le_bytes());
            out.extend_from_slice(&d.root.0.to_le_bytes());
        }
        Ok(out)
    }

    /// Decode a `(key, value)` pair from the directory tree. Any violation returns XX001.
    pub fn decode_key_value(key: &[u8], value: &[u8]) -> Result<HistoryEntry> {
        let (branch, commit_seq) = decode_history_key(key)?;
        let Some(&version) = value.first() else {
            return Err(error::directory_corrupt("empty history entry"));
        };
        if version != HISTORY_ENTRY_VERSION {
            return Err(error::directory_corrupt(format!(
                "unsupported history entry version {version}"
            )));
        }
        if value.len() < HISTORY_VALUE_HEADER_LEN {
            return Err(error::directory_corrupt("truncated history entry"));
        }
        let time_bytes: [u8; 8] = value
            .get(1..9)
            .and_then(|s| <[u8; 8]>::try_from(s).ok())
            .ok_or_else(|| error::directory_corrupt("truncated history entry"))?;
        let root_bytes: [u8; 8] = value
            .get(9..17)
            .and_then(|s| <[u8; 8]>::try_from(s).ok())
            .ok_or_else(|| error::directory_corrupt("truncated history entry"))?;
        let count_bytes: [u8; 4] = value
            .get(17..21)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
            .ok_or_else(|| error::directory_corrupt("truncated history entry"))?;
        let count = usize::try_from(u32::from_le_bytes(count_bytes))
            .map_err(|_| error::directory_corrupt("history entry database count overflow"))?;
        let expected_len = count
            .checked_mul(HISTORY_DB_ENTRY_LEN)
            .and_then(|n| n.checked_add(HISTORY_VALUE_HEADER_LEN))
            .ok_or_else(|| error::directory_corrupt("history entry length overflow"))?;
        if value.len() < expected_len {
            return Err(error::directory_corrupt("truncated history entry"));
        }
        if value.len() > expected_len {
            return Err(error::directory_corrupt("trailing bytes in history entry"));
        }
        let mut extra_databases = Vec::with_capacity(count);
        for i in 0..count {
            let off = HISTORY_VALUE_HEADER_LEN + i * HISTORY_DB_ENTRY_LEN;
            let oid_bytes: [u8; 4] = value
                .get(off..off + 4)
                .and_then(|s| <[u8; 4]>::try_from(s).ok())
                .ok_or_else(|| error::directory_corrupt("truncated history entry"))?;
            let db_root_bytes: [u8; 8] = value
                .get(off + 4..off + 12)
                .and_then(|s| <[u8; 8]>::try_from(s).ok())
                .ok_or_else(|| error::directory_corrupt("truncated history entry"))?;
            extra_databases.push(DatabaseRoot {
                db_oid: u32::from_le_bytes(oid_bytes),
                root: PageId(u64::from_le_bytes(db_root_bytes)),
            });
        }
        let entry = HistoryEntry {
            branch,
            commit_seq,
            time_us: u64::from_le_bytes(time_bytes),
            data_root: PageId(u64::from_le_bytes(root_bytes)),
            extra_databases,
        };
        if let Err(msg) = entry.validate() {
            return Err(error::directory_corrupt(format!("invalid history entry: {msg}")));
        }
        Ok(entry)
    }

    /// Every non-NONE root kept alive by this history entry, with GC labels.
    pub fn live_roots(&self) -> Vec<(String, PageId)> {
        let mut out = Vec::with_capacity(1 + self.extra_databases.len());
        let prefix = format!("history {} commit {}", self.branch, self.commit_seq.0);
        if !self.data_root.is_none() {
            out.push((prefix.clone(), self.data_root));
        }
        for d in &self.extra_databases {
            if !d.root.is_none() {
                out.push((format!("{prefix} database {}", d.db_oid), d.root));
            }
        }
        out
    }

    /// Approximate serialized directory entry size (key + value bytes).
    pub fn encoded_len(&self) -> usize {
        HISTORY_KEY_LEN + HISTORY_VALUE_HEADER_LEN + self.extra_databases.len() * HISTORY_DB_ENTRY_LEN
    }
}

/// Selector for historical point-in-time branch create or reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryTarget {
    /// Timestamp in Unix microseconds (last commit at or before this time).
    TimeUs(u64),
    /// LSN (`commit_seq * 4096` until redo log).
    Lsn(u64),
    /// Exact or last retained commit sequence `<= seq`.
    CommitSeq(CommitSeq),
}

/// Reason history was most recently trimmed (reported by `history` and `status`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrimReason {
    #[default]
    None,
    Time,
    Size,
    DiskPressure,
    Purge,
}

/// Metadata stored under `Mhistory_trimmed`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryTrimInfo {
    pub reason: TrimReason,
    pub oldest_time_us: u64,
    pub oldest_commit_seq: u64,
    pub purged_before_us: u64,
    pub trimmed_count: u64,
}

/// Retention policy for commit history (§2 C7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPolicy {
    /// `pgarbor.history_window` (default 24h).
    pub window_us: u64,
    /// `pgarbor.history_size` (default 1 GiB).
    pub max_size_bytes: u64,
    /// Strict floor (never lower than 10 minutes = [`HISTORY_FLOOR_US`]).
    pub floor_us: u64,
    /// Enabled only when filesystem hole punching is supported.
    pub enabled: bool,
}

impl Default for HistoryPolicy {
    fn default() -> Self {
        Self {
            window_us: DEFAULT_HISTORY_WINDOW_US,
            max_size_bytes: DEFAULT_HISTORY_SIZE_BYTES,
            floor_us: HISTORY_FLOOR_US,
            enabled: true,
        }
    }
}

impl HistoryPolicy {
    /// Effective floor strictly enforcing the 10-minute minimum.
    pub fn effective_floor_us(&self) -> u64 {
        self.floor_us.max(HISTORY_FLOOR_US)
    }
}

/// Outcome of [`trim_history`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrimHistoryReport {
    pub removed_entries: u64,
    pub remaining_entries: u64,
    pub reason: TrimReason,
    pub oldest_time_us: Option<u64>,
    pub oldest_commit_seq: Option<CommitSeq>,
    pub floor_protected_entries: u64,
    pub warnings: Vec<String>,
}

/// Outcome of [`purge_history_before`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PurgeHistoryReport {
    pub removed_entries: u64,
    pub before_time_us: u64,
    pub bypassed_floor: bool,
    pub warning: String,
}

/// Recorded file identity and page generation stored under `Mfile_identity` (C6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentityRecord {
    pub dev: u64,
    pub ino: u64,
    pub page_generation: u64,
}

impl FileIdentityRecord {
    pub fn identity(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.dev.to_le_bytes());
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.page_generation.to_le_bytes());
        out
    }
    pub fn decode(bytes: &[u8]) -> Result<FileIdentityRecord> {
        if bytes.len() != 24 {
            return Err(error::directory_corrupt("bad file identity marker"));
        }
        let dev = u64::from_le_bytes(
            bytes[0..8].try_into().map_err(|_| error::directory_corrupt("bad file identity marker"))?,
        );
        let ino = u64::from_le_bytes(
            bytes[8..16].try_into().map_err(|_| error::directory_corrupt("bad file identity marker"))?,
        );
        let page_generation = u64::from_le_bytes(
            bytes[16..24].try_into().map_err(|_| error::directory_corrupt("bad file identity marker"))?,
        );
        Ok(FileIdentityRecord { dev, ino, page_generation })
    }
}

#[path = "history_ops.rs"]
mod history_ops;
pub use history_ops::{
    advance_head_with_history, create_branch_at, create_snapshot, drop_snapshot,
    purge_history_before, record_history_commit, reset, reset_at, resolve_history_target,
    trim_history, DiffBase, DiffRoots, ResetReport,
};
pub(crate) use history_ops::{diff_roots, retained_fork};

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
