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
use crate::directory;
use crate::error;
use crate::name;
use crate::options::{BranchRef, CreateOptions, ResetOptions, ResetTarget};
use crate::ops::OpCtx;
use crate::record::{
    BranchRecord, DatabaseRoot, ForkBase, ForkPoint, ForkStatus, NamedSnapshot, SnapshotKind,
    MAX_SNAPSHOTS_PER_BRANCH, POSTGRES_DATABASE_OID,
};
use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, Oid, PageId, PgError, Result, SqlState};
use pgarbor_storage::gc::{
    disk_usage_warning, DEFAULT_HISTORY_SIZE_BYTES, DEFAULT_HISTORY_WINDOW_US, HISTORY_FLOOR_US,
};
use pgarbor_storage::Snapshot;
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

/// Record a commit history entry for `branch_id` with monotonic timestamp `max(clock_us, prev + 1)`.
/// Caller must set `FEATURE_HISTORY_RECLAIM` on the enclosing `WriteTxn` before committing.
pub fn record_history_commit(
    dir: &mut dyn KvWrite,
    branch_id: &BranchId,
    commit_seq: CommitSeq,
    clock_us: u64,
    data_root: PageId,
    extra_databases: &[DatabaseRoot],
) -> Result<HistoryEntry> {
    let prev = directory::latest_history_entry(&*dir, branch_id)?;
    let time_us = match prev {
        Some(p) => clock_us.max(p.time_us.saturating_add(1)),
        None => clock_us,
    };
    let entry = HistoryEntry {
        branch: *branch_id,
        commit_seq,
        time_us,
        data_root,
        extra_databases: extra_databases.to_vec(),
    };
    directory::store_history_entry(dir, &entry)?;
    Ok(entry)
}

/// Atomically advance a branch head and write its `(branch, commit_seq) -> (time_us, data_root, extra_dbs)`
/// history entry in the same directory update.
pub fn advance_head_with_history(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    id: &BranchId,
    expected_generation: u64,
    db_oid: Oid,
    new_root: PageId,
    clock_us: u64,
) -> Result<(BranchRecord, HistoryEntry)> {
    let rec = crate::ops::advance_head(dir, ctx, id, expected_generation, db_oid, new_root)?;
    let entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        clock_us,
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((rec, entry))
}

/// Resolve a [`HistoryTarget`] against a branch's retained history entries.
pub fn resolve_history_target(
    dir: &dyn KvRead,
    branch: &BranchRecord,
    target: &HistoryTarget,
) -> Result<HistoryEntry> {
    match target {
        HistoryTarget::TimeUs(t) => directory::lookup_history_at_time(dir, &branch.id, &branch.name, *t),
        HistoryTarget::Lsn(lsn) => directory::lookup_history_at_lsn(dir, &branch.id, &branch.name, *lsn),
        HistoryTarget::CommitSeq(seq) => {
            directory::lookup_history_at_lsn(dir, &branch.id, &branch.name, commit_seq_to_lsn(*seq))
        }
    }
}

/// Create a branch from a historical entry inside ONE directory update (call under the writer lock
/// so a concurrent trim cannot drop the entry between lookup and branch creation).
pub fn create_branch_at(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    name: &str,
    source_branch: &BranchRef,
    target: &HistoryTarget,
    opts: &CreateOptions,
) -> Result<(BranchRecord, HistoryEntry)> {
    name::validate_branch_name(name)?;
    if directory::lookup_name(&*dir, name)?.is_some() {
        return Err(error::branch_exists(name));
    }
    let src = directory::resolve(&*dir, source_branch)?;
    let entry = resolve_history_target(&*dir, &src, target)?;
    let id = opts.id.unwrap_or_else(crate::ops::new_branch_id);
    if directory::load_record(&*dir, &id)?.is_some() {
        return Err(PgError::new(
            SqlState::DUPLICATE_OBJECT,
            format!("branch with id {id} already exists"),
        ));
    }
    let mut rec = BranchRecord::new_active(
        id,
        name,
        Some(src.id),
        entry.data_root,
        ctx.commit_seq,
        ctx.now_unix_ms,
    );
    rec.extra_databases = entry.extra_databases.clone();
    rec.fork = Some(ForkPoint {
        source: src.id,
        seq: entry.commit_seq,
        unix_ms: entry.time_us / 1_000,
        base: ForkBase::Retained {
            root: entry.data_root,
            databases: entry.extra_databases.clone(),
        },
    });
    directory::store_record(dir, &rec)?;
    directory::store_name(dir, name, &id)?;
    let new_entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        ctx.now_unix_ms.saturating_mul(1_000),
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((rec, new_entry))
}

/// Reset a branch to a historical entry inside ONE directory update (call under the writer lock).
/// Keeps the old head as a named recovery snapshot when `opts.recovery_snapshot` is set, bumps
/// `generation`, and records a new history entry for the reset commit itself.
pub fn reset_at(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    branch: &BranchRef,
    target: &HistoryTarget,
    opts: &ResetOptions,
    clock_us: u64,
) -> Result<(ResetReport, HistoryEntry)> {
    let mut rec = directory::resolve(&*dir, branch)?;
    directory::require_no_prepared(&*dir, &rec.id, &rec.name)?;
    let entry = resolve_history_target(&*dir, &rec, target)?;
    let recovery_label = match opts.recovery_snapshot.as_deref() {
        Some(label) => {
            name::validate_snapshot_label(label)?;
            check_snapshot_slot(&rec, label)?;
            Some(label)
        }
        None => None,
    };
    let generation = rec
        .generation
        .checked_add(1)
        .ok_or_else(|| PgError::internal("branch generation overflow"))?;
    let previous_root = rec.data_root;
    let previous_fork = rec.known_fork();
    if let Some(label) = recovery_label {
        rec.snapshots.push(NamedSnapshot {
            label: label.to_string(),
            root: previous_root,
            created_seq: ctx.commit_seq,
            created_unix_ms: ctx.now_unix_ms,
            kind: SnapshotKind::ResetRecovery,
            fork: previous_fork,
        });
    }
    rec.data_root = entry.data_root;
    rec.extra_databases = entry.extra_databases.clone();
    rec.head_seq = ctx.commit_seq;
    rec.generation = generation;
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    let new_entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        clock_us,
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((
        ResetReport {
            branch: rec,
            previous_root,
            new_root: entry.data_root,
            recovery_snapshot: recovery_label.map(str::to_string),
        },
        new_entry,
    ))
}

/// Apply retention policy (`history_window` 24h, `history_size` 1 GiB, strict 10-minute floor).
/// Never trims entries inside the last 10 minutes (not by time, size, or disk pressure), and
/// always retains the newest entry of each branch.
pub fn trim_history(
    dir: &mut dyn KvWrite,
    policy: &HistoryPolicy,
    now_us: u64,
    estimated_history_bytes: u64,
    disk_pressure: bool,
) -> Result<TrimHistoryReport> {
    let mut warnings = Vec::new();
    if let Some(w) = disk_usage_warning(estimated_history_bytes, policy.max_size_bytes, "history") {
        warnings.push(w);
    }

    let floor_us = policy.effective_floor_us();
    let branches = directory::list(&*dir, true)?;
    let mut all_entries: Vec<HistoryEntry> = Vec::new();
    let mut latest_per_branch: HashSet<(BranchId, u64)> = HashSet::new();
    for b in &branches {
        let entries = directory::list_history(&*dir, &b.id)?;
        if let Some(last) = entries.last() {
            latest_per_branch.insert((last.branch, last.commit_seq.0));
        }
        all_entries.extend(entries);
    }
    all_entries.sort_by_key(|e| (e.time_us, e.commit_seq.0, e.branch));

    let total_entries = all_entries.len() as u64;
    let floor_cutoff = now_us.saturating_sub(floor_us);
    let window_cutoff = now_us.saturating_sub(policy.window_us.max(floor_us));

    let mut cur_bytes = estimated_history_bytes;
    let mut removed = 0u64;
    let mut floor_protected = 0u64;
    let mut reason = TrimReason::None;
    let mut remaining: Vec<HistoryEntry> = Vec::with_capacity(all_entries.len());

    // Proportional byte estimate per entry when callers pass aggregate history bytes.
    let avg_entry_bytes = estimated_history_bytes
        .checked_div(total_entries)
        .map_or(0, |n| n.max(1));

    for entry in all_entries {
        let is_latest = latest_per_branch.contains(&(entry.branch, entry.commit_seq.0));
        let protected_by_floor = entry.time_us >= floor_cutoff;
        if protected_by_floor {
            floor_protected += 1;
            remaining.push(entry);
            continue;
        }
        if is_latest {
            remaining.push(entry);
            continue;
        }
        let expired_by_time = entry.time_us < window_cutoff;
        let over_size_cap = policy.max_size_bytes > 0 && cur_bytes > policy.max_size_bytes;
        if expired_by_time || over_size_cap || disk_pressure {
            directory::delete_history_entry(dir, &entry.branch, entry.commit_seq)?;
            removed += 1;
            cur_bytes = cur_bytes.saturating_sub(avg_entry_bytes.max(entry.encoded_len() as u64));
            if reason == TrimReason::None {
                reason = if expired_by_time {
                    TrimReason::Time
                } else if over_size_cap {
                    TrimReason::Size
                } else {
                    TrimReason::DiskPressure
                };
            }
        } else {
            remaining.push(entry);
        }
    }

    let oldest = remaining.first();
    let oldest_time_us = oldest.map(|e| e.time_us);
    let oldest_commit_seq = oldest.map(|e| e.commit_seq);

    if removed > 0 {
        let mut info = directory::history_trim_info(&*dir)?.unwrap_or_default();
        info.reason = reason;
        info.oldest_time_us = oldest_time_us.unwrap_or(0);
        info.oldest_commit_seq = oldest_commit_seq.map_or(0, |s| s.0);
        info.trimmed_count = info.trimmed_count.saturating_add(removed);
        directory::store_history_trim_info(dir, &info)?;
    } else if disk_pressure && floor_protected > 0 {
        warnings.push("history trim stopped at the 10-minute floor despite disk pressure".to_string());
    }

    Ok(TrimHistoryReport {
        removed_entries: removed,
        remaining_entries: remaining.len() as u64,
        reason,
        oldest_time_us,
        oldest_commit_seq,
        floor_protected_entries: floor_protected,
        warnings,
    })
}

/// Emergency `history purge --before T`: deletes entries strictly older than `before_time_us`,
/// bypassing the 10-minute floor/grace time for secrets and emergencies, returning an explicit
/// warning message.
pub fn purge_history_before(
    dir: &mut dyn KvWrite,
    branch: Option<&BranchId>,
    before_time_us: u64,
    now_us: u64,
) -> Result<PurgeHistoryReport> {
    let target_branches: Vec<BranchId> = match branch {
        Some(id) => vec![*id],
        None => directory::list(&*dir, true)?.into_iter().map(|b| b.id).collect(),
    };
    let floor_cutoff = now_us.saturating_sub(HISTORY_FLOOR_US);
    let mut removed = 0u64;
    let mut bypassed_floor = false;
    let mut oldest_remaining: Option<(u64, u64)> = None;

    for bid in target_branches {
        let entries = directory::list_history(&*dir, &bid)?;
        let last_seq = entries.last().map(|e| e.commit_seq);
        for entry in entries {
            // Keep the branch's current head entry so its head remains indexed.
            if entry.time_us < before_time_us && Some(entry.commit_seq) != last_seq {
                if entry.time_us >= floor_cutoff {
                    bypassed_floor = true;
                }
                directory::delete_history_entry(dir, &entry.branch, entry.commit_seq)?;
                removed += 1;
            } else {
                let cur = (entry.time_us, entry.commit_seq.0);
                oldest_remaining = Some(match oldest_remaining {
                    Some(prev) => prev.min(cur),
                    None => cur,
                });
            }
        }
    }

    let warning = if bypassed_floor {
        format!(
            "WARNING: emergency history purge before {} bypassed the 10-minute floor/grace period ({removed} entries removed)",
            format_unix_us_rfc3339(before_time_us)
        )
    } else {
        format!(
            "WARNING: history purge before {} permanently removes recovery points ({removed} entries removed)",
            format_unix_us_rfc3339(before_time_us)
        )
    };

    let mut info = directory::history_trim_info(&*dir)?.unwrap_or_default();
    info.reason = TrimReason::Purge;
    info.purged_before_us = info.purged_before_us.max(before_time_us);
    info.oldest_time_us = oldest_remaining.map_or(0, |x| x.0);
    info.oldest_commit_seq = oldest_remaining.map_or(0, |x| x.1);
    info.trimmed_count = info.trimmed_count.saturating_add(removed);
    directory::store_history_trim_info(dir, &info)?;

    Ok(PurgeHistoryReport {
        removed_entries: removed,
        before_time_us,
        bypassed_floor,
        warning,
    })
}

// CONTRACT
/// Outcome of a reset.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResetReport {
    pub branch: BranchRecord,
    pub previous_root: PageId,
    pub new_root: PageId,
    /// Label of the recovery snapshot that now holds `previous_root`, if requested.
    pub recovery_snapshot: Option<String>,
}

/// Snapshot the branch's current `data_root` under `label` (kind `User`).
/// Errors: resolve (active only); invalid label → 42602 `invalid snapshot name`; label exists on
/// the branch → `error::snapshot_exists(branch, label)`; `snapshots.len() >=
/// MAX_SNAPSHOTS_PER_BRANCH` → `error::too_many_snapshots`. Appends
/// `NamedSnapshot { label, root: data_root, created_seq: ctx.commit_seq, created_unix_ms: now,
/// kind: User, fork: the branch's fork point }`, `updated_unix_ms = now`, stores the record.
/// Generation unchanged.
pub fn create_snapshot(dir: &mut dyn KvWrite, ctx: &OpCtx, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
    let mut rec = directory::resolve(&*dir, branch)?;
    name::validate_snapshot_label(label)?;
    check_snapshot_slot(&rec, label)?;
    let snap = NamedSnapshot {
        label: label.to_string(),
        root: rec.data_root,
        created_seq: ctx.commit_seq,
        created_unix_ms: ctx.now_unix_ms,
        kind: SnapshotKind::User,
        fork: rec.known_fork(),
    };
    rec.snapshots.push(snap.clone());
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    Ok(snap)
}

/// Remove a named snapshot (any kind). Absent → `error::snapshot_not_found`. Returns it.
/// Stamps `updated_unix_ms = now` on the record; generation unchanged.
pub fn drop_snapshot(dir: &mut dyn KvWrite, ctx: &OpCtx, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
    let mut rec = directory::resolve(&*dir, branch)?;
    let Some(pos) = rec.snapshots.iter().position(|s| s.label == label) else {
        return Err(error::snapshot_not_found(&rec.name, label));
    };
    let removed = rec.snapshots.remove(pos);
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    Ok(removed)
}

/// Reset `branch` to `target`:
/// - `Snapshot(label)` → that snapshot of the SAME branch (absent → `snapshot_not_found`);
///   extra databases unchanged.
/// - `Branch(other)` → other's current `data_root` and `extra_databases` (resolving `other` to
///   the same branch is allowed and only bumps the generation).
/// - `Parent` → parent's current head; no parent / parent deleted → 55000
///   `branch "<name>" has no parent` / `parent of branch "<name>" has been deleted`.
///   If `opts.recovery_snapshot = Some(l)`: validate `l`, it must not already exist
///   (`snapshot_exists`), limit check, and append `NamedSnapshot{label: l, root: previous data_root,
/// kind: ResetRecovery, created_seq: ctx.commit_seq, ..}` BEFORE switching roots.
///   Then: `data_root = new_root`, `head_seq = ctx.commit_seq`, `generation += 1`,
///   `updated_unix_ms = now`; store. Parent pointer is unchanged.
///
/// Fork point (only for a branch with a parent): "since the fork" must keep meaning "changed by this
/// branch", so it moves whenever the branch takes over someone else's state. `Branch` and `Parent`
/// set it to the state taken over; `ForkPoint` keeps it; `Snapshot` brings back the one the snapshot was taken under, and
/// an `Inherited` snapshot (the source's state, not this branch's) is itself the new fork point.
/// Active-session checks and in-memory cache invalidation (sequences, id allocators) are done by
/// pgarbor-core's `Engine::reset_branch` around this call.
pub fn reset(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    branch: &BranchRef,
    target: &ResetTarget,
    opts: &ResetOptions,
) -> Result<ResetReport> {
    // Everything that can fail is evaluated before the first write.
    let mut rec = directory::resolve(&*dir, branch)?;
    directory::require_no_prepared(&*dir, &rec.id, &rec.name)?;
    let previous_fork = rec.known_fork();
    let (new_root, new_extra, new_fork) = resolve_target(&*dir, ctx, &rec, target)?;
    let recovery_label = match opts.recovery_snapshot.as_deref() {
        Some(label) => {
            name::validate_snapshot_label(label)?;
            check_snapshot_slot(&rec, label)?;
            Some(label)
        }
        None => None,
    };
    let generation = rec.generation.checked_add(1).ok_or_else(|| PgError::internal("branch generation overflow"))?;

    let previous_root = rec.data_root;
    // Backfill snapshots created by an older version before moving the branch's fork point,
    // otherwise their fallback in `resolve_target` (`f.seq <= snap.created_seq`) strands them.
    if let Some(prev) = &previous_fork
        && new_fork.as_ref() != Some(prev)
    {
        for snap in &mut rec.snapshots {
            if snap.kind != SnapshotKind::Inherited && snap.fork.is_none() && prev.seq <= snap.created_seq {
                snap.fork = Some(prev.clone());
            }
        }
    }
    if let Some(label) = recovery_label {
        rec.snapshots.push(NamedSnapshot {
            label: label.to_string(),
            root: previous_root,
            created_seq: ctx.commit_seq,
            created_unix_ms: ctx.now_unix_ms,
            kind: SnapshotKind::ResetRecovery,
            fork: previous_fork,
        });
    }
    rec.fork = new_fork;
    rec.data_root = new_root;
    if let Some(extra) = new_extra {
        rec.extra_databases = extra;
    }
    rec.head_seq = ctx.commit_seq;
    rec.generation = generation;
    rec.updated_unix_ms = ctx.now_unix_ms;

    directory::store_record(dir, &rec)?;
    Ok(ResetReport {
        branch: rec,
        previous_root,
        new_root,
        recovery_snapshot: recovery_label.map(str::to_string),
    })
}

/// Shared check for a snapshot label being added to `rec`: the label must be unused and the
/// per-branch limit must not be reached. The label itself is validated by the caller.
fn check_snapshot_slot(rec: &BranchRecord, label: &str) -> Result<()> {
    if rec.snapshot(label).is_some() {
        return Err(error::snapshot_exists(&rec.name, label));
    }
    if rec.snapshots.len() >= MAX_SNAPSHOTS_PER_BRANCH {
        return Err(error::too_many_snapshots(&rec.name, MAX_SNAPSHOTS_PER_BRANCH));
    }
    Ok(())
}

/// Root, (optionally) extra databases and fork point a reset takes from `target`. `None` extra
/// databases means "keep the branch's own". Read-only: called before any write.
fn resolve_target(
    dir: &dyn KvRead,
    ctx: &OpCtx,
    rec: &BranchRecord,
    target: &ResetTarget,
) -> Result<(PageId, Option<Vec<DatabaseRoot>>, Option<ForkPoint>)> {
    // The branch starts over from `root`, which belongs to `source`. A branch without a parent has
    // no fork point, whatever it is reset to.
    let forked_from = |source: BranchId, root: PageId, databases: &[DatabaseRoot]| {
        rec.parent.map(|_| ForkPoint {
            source,
            seq: ctx.commit_seq,
            unix_ms: ctx.now_unix_ms,
            base: ForkBase::Retained { root, databases: databases.to_vec() },
        })
    };
    let from_branch = |src: BranchRecord| {
        let fork = forked_from(src.id, src.data_root, &src.extra_databases);
        (src.data_root, Some(src.extra_databases), fork)
    };
    match target {
        ResetTarget::Snapshot(label) => {
            let snap = rec.snapshot(label).ok_or_else(|| error::snapshot_not_found(&rec.name, label))?;
            let fork = match (snap.kind, rec.parent) {
                (SnapshotKind::Inherited, Some(parent)) => forked_from(parent, snap.root, &rec.extra_databases),
                _ if snap.fork.is_some() => snap.fork.clone(),
                // Taken by an older version. The current fork point applies if it is the older of the two.
                _ => rec.known_fork().filter(|f| f.seq <= snap.created_seq),
            };
            Ok((snap.root, None, fork))
        }
        ResetTarget::Branch(other) => {
            let src = directory::resolve(dir, other)?;
            if src.id == rec.id {
                return Ok((rec.data_root, None, rec.known_fork()));
            }
            Ok(from_branch(src))
        }
        ResetTarget::ForkPoint => {
            let (fork, root, databases) = retained_fork(rec)?;
            Ok((root, Some(databases), Some(fork)))
        }
        ResetTarget::Parent => {
            let Some(parent_id) = rec.parent.as_ref() else {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("branch \"{}\" has no parent", rec.name),
                ));
            };
            match directory::load_record(dir, parent_id)? {
                Some(parent) if parent.is_active() => Ok(from_branch(parent)),
                _ => Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("parent of branch \"{}\" has been deleted", rec.name),
                )),
            }
        }
    }
}

/// What [`diff_roots`] measures a branch against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffBase {
    /// The state the branch was forked (or last reset) from.
    ForkPoint,
    /// The head of another branch.
    Branch(BranchRef),
    /// A named snapshot of the branch itself.
    Snapshot(String),
}

/// The two "postgres" database trees of a diff, both readable through `snapshot`.
pub struct DiffRoots {
    pub snapshot: Snapshot,
    /// Name of the branch whose head is compared.
    pub branch: String,
    pub head_root: PageId,
    pub head_seq: CommitSeq,
    pub base_root: PageId,
    /// Commit the base state belongs to.
    pub base_seq: CommitSeq,
    /// Additional logical database roots on the head side (excluding `postgres`).
    pub head_extra_databases: Vec<DatabaseRoot>,
    /// Additional logical database roots on the base side (excluding `postgres`).
    pub base_extra_databases: Vec<DatabaseRoot>,
}

/// Resolve both sides of a diff of `branch` in one snapshot, so that concurrent commits and branch
/// operations cannot mix two states.
pub(crate) fn diff_roots(snapshot: Snapshot, branch: &BranchRef, base: &DiffBase) -> Result<DiffRoots> {
    let dir = snapshot.directory();
    let rec = directory::resolve(&dir, branch)?;
    let head_extra_databases = rec.extra_databases.clone();
    let (base_root, base_seq, base_extra_databases) = match base {
        DiffBase::ForkPoint => {
            let (fork, root, databases) = retained_fork(&rec)?;
            (root, fork.seq, databases)
        }
        DiffBase::Branch(other) => {
            let other = directory::resolve(&dir, other)?;
            (other.data_root, other.head_seq, other.extra_databases.clone())
        }
        DiffBase::Snapshot(label) => {
            let snap = rec.snapshot(label).ok_or_else(|| error::snapshot_not_found(&rec.name, label))?;
            if !rec.extra_databases.is_empty() {
                return Err(PgError::unimplemented(
                    "BR-06",
                    "comparing branches with several databases against a snapshot",
                ));
            }
            (snap.root, snap.created_seq, Vec::new())
        }
    };
    drop(dir);
    Ok(DiffRoots {
        head_root: rec.data_root,
        head_seq: rec.head_seq,
        branch: rec.name,
        base_root,
        base_seq,
        head_extra_databases,
        base_extra_databases,
        snapshot,
    })
}

/// The fork point of `rec` with the roots it keeps, or 55000 saying why there is none to read.
pub(crate) fn retained_fork(rec: &BranchRecord) -> Result<(ForkPoint, PageId, Vec<DatabaseRoot>)> {
    let fork = match rec.fork_status() {
        ForkStatus::Recorded(fork) => fork,
        ForkStatus::NoParent => return Err(error::no_fork_point(&rec.name)),
        ForkStatus::NotRecorded => return Err(error::fork_not_recorded(&rec.name)),
    };
    match &fork.base {
        ForkBase::Retained { root, databases } => {
            let (root, databases) = (*root, databases.clone());
            Ok((fork, root, databases))
        }
        ForkBase::Released { .. } => Err(error::fork_released(&rec.name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{self, OpCtx};
    use crate::options::{CreateOptions, CreateSource};
    use crate::record::BranchState;
    use pgarbor_common::{BranchId, CommitSeq, MemKv};

    fn ctx(seq: u64) -> OpCtx {
        OpCtx { commit_seq: CommitSeq(seq), now_unix_ms: 1_000 + seq }
    }

    /// Fresh directory with a `main` branch whose data root is `PageId(10)`.
    fn setup() -> (MemKv, BranchId) {
        let mut kv = MemKv::default();
        let rec = ops::initialize(&mut kv, &ctx(1), "main", PageId(10), None).unwrap();
        (kv, rec.id)
    }

    fn main_ref() -> BranchRef {
        BranchRef::name("main")
    }

    fn load(kv: &MemKv, id: &BranchId) -> BranchRecord {
        directory::load_record(kv, id).unwrap().unwrap()
    }

    /// Move `main`'s data root (database oid 5) to `root` without bumping the generation.
    fn set_main_root(kv: &mut MemKv, id: &BranchId, seq: u64, root: u64) {
        let generation = load(kv, id).generation;
        ops::advance_head(kv, &ctx(seq), id, generation, 5, PageId(root)).unwrap();
    }

    #[test]
    fn snapshot_then_reset_restores_root() {
        let (mut kv, id) = setup();
        let snap = create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
        assert_eq!(snap.root, PageId(10));
        assert_eq!(snap.created_seq, CommitSeq(2));
        assert_eq!(snap.kind, SnapshotKind::User);
        set_main_root(&mut kv, &id, 3, 20);
        let rep = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &ResetOptions::default())
            .unwrap();
        assert_eq!(rep.previous_root, PageId(20));
        assert_eq!(rep.new_root, PageId(10));
        assert_eq!(rep.recovery_snapshot, None);
        let after = load(&kv, &id);
        assert_eq!(after.data_root, PageId(10));
        assert_eq!(after.head_seq, CommitSeq(4));
        assert_eq!(after.generation, 2);
        assert_eq!(after.snapshots.len(), 1);
    }

    #[test]
    fn reset_with_recovery_keeps_old_root() {
        let (mut kv, id) = setup();
        create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
        set_main_root(&mut kv, &id, 3, 20);
        let opts = ResetOptions { recovery_snapshot: Some("pre-reset".into()) };
        let rep = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &opts).unwrap();
        assert_eq!(rep.recovery_snapshot.as_deref(), Some("pre-reset"));
        let after = load(&kv, &id);
        let rec_snap = after.snapshot("pre-reset").unwrap();
        assert_eq!(rec_snap.root, PageId(20));
        assert_eq!(rec_snap.kind, SnapshotKind::ResetRecovery);
        assert_eq!(rec_snap.created_seq, CommitSeq(4));
        assert_eq!(after.data_root, PageId(10));
        assert_eq!(after.snapshots.len(), 2);
    }

    #[test]
    fn duplicate_label_is_42710() {
        let (mut kv, id) = setup();
        create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
        let err = create_snapshot(&mut kv, &ctx(3), &main_ref(), "s1").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42710");
        assert_eq!(err.message, "snapshot \"s1\" already exists on branch \"main\"");
        // A recovery label colliding with an existing snapshot fails the same way, unchanged.
        let before = kv.clone();
        let opts = ResetOptions { recovery_snapshot: Some("s1".into()) };
        let err = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &opts).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42710");
        assert_eq!(kv.map, before.map);
        assert_eq!(load(&kv, &id).generation, 1);
    }

    #[test]
    fn invalid_label_is_42602() {
        let (mut kv, _) = setup();
        let err = create_snapshot(&mut kv, &ctx(2), &main_ref(), "bad label").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42602");
    }

    #[test]
    fn drop_snapshot_removes_and_reports_absence() {
        let (mut kv, id) = setup();
        create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
        let removed = drop_snapshot(&mut kv, &ctx(3), &main_ref(), "s1").unwrap();
        assert_eq!(removed.label, "s1");
        assert!(load(&kv, &id).snapshots.is_empty());
        let err = drop_snapshot(&mut kv, &ctx(4), &main_ref(), "s1").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "snapshot \"s1\" of branch \"main\" does not exist");
    }

    #[test]
    fn reset_to_parent() {
        let (mut kv, id) = setup();
        let feat = ops::create(&mut kv, &ctx(2), "feat", &CreateSource::branch("main"), &CreateOptions::default())
            .unwrap();
        set_main_root(&mut kv, &id, 3, 30);
        let rep = reset(&mut kv, &ctx(4), &BranchRef::name("feat"), &ResetTarget::Parent, &ResetOptions::default())
            .unwrap();
        assert_eq!(rep.previous_root, PageId(10));
        assert_eq!(rep.new_root, PageId(30));
        let after = load(&kv, &feat.id);
        assert_eq!(after.data_root, PageId(30));
        assert_eq!(after.parent, Some(id));
    }

    /// Root of the retained fork point and the branch it came from.
    fn fork_of(rec: &BranchRecord) -> Option<(BranchId, PageId)> {
        let fork = rec.fork.as_ref()?;
        fork.database_root(crate::record::POSTGRES_DATABASE_OID).map(|root| (fork.source, root))
    }

    #[test]
    fn first_commit_to_an_older_branch_records_its_fork_point() {
        let (mut kv, main) = setup();
        let feat = BranchId([7; 16]);
        // As an older version left it: a parent, but no fork point.
        let old = BranchRecord::new_active(feat, "feat", Some(main), PageId(10), CommitSeq(2), 1_002);
        directory::store_record(&mut kv, &old).unwrap();
        directory::store_name(&mut kv, "feat", &feat).unwrap();
        assert_eq!(fork_of(&load(&kv, &feat)), None);

        ops::advance_head(&mut kv, &ctx(3), &feat, 1, 5, PageId(20)).unwrap();
        let after = load(&kv, &feat);
        assert_eq!(after.data_root, PageId(20));
        assert_eq!(fork_of(&after), Some((main, PageId(10))));
        assert_eq!(after.fork.as_ref().map(|f| f.seq), Some(CommitSeq(2)));
        // Later commits leave it alone, and the parent never gets one.
        ops::advance_head(&mut kv, &ctx(4), &feat, 1, 5, PageId(21)).unwrap();
        assert_eq!(load(&kv, &feat).fork, after.fork);
        set_main_root(&mut kv, &main, 5, 30);
        assert_eq!(load(&kv, &main).fork, None);
    }

    #[test]
    fn reset_to_an_inherited_snapshot_forks_from_it() {
        let (mut kv, main) = setup();
        create_snapshot(&mut kv, &ctx(2), &main_ref(), "release").unwrap();
        set_main_root(&mut kv, &main, 3, 20);
        let opts = CreateOptions { copy_snapshots: true, ..CreateOptions::default() };
        let feat = ops::create(&mut kv, &ctx(4), "feat", &CreateSource::branch("main"), &opts).unwrap();
        assert_eq!(fork_of(&feat), Some((main, PageId(20))));
        let name = BranchRef::name("feat");
        create_snapshot(&mut kv, &ctx(5), &name, "own").unwrap();
        ops::advance_head(&mut kv, &ctx(6), &feat.id, 1, 5, PageId(25)).unwrap();

        // The inherited snapshot is main's state, so none of it counts as a change made by `feat`.
        let to = |label: &str| ResetTarget::Snapshot(label.into());
        reset(&mut kv, &ctx(7), &name, &to("release"), &ResetOptions::default()).unwrap();
        let after = load(&kv, &feat.id);
        assert_eq!(after.data_root, PageId(10));
        assert_eq!(fork_of(&after), Some((main, PageId(10))));
        assert_eq!(after.fork.map(|f| f.seq), Some(CommitSeq(7)));

        // The branch's own snapshot brings back the fork point it was taken under.
        reset(&mut kv, &ctx(8), &name, &to("own"), &ResetOptions::default()).unwrap();
        let after = load(&kv, &feat.id);
        assert_eq!(fork_of(&after), Some((main, PageId(20))));
        assert_eq!(after.fork.map(|f| f.seq), Some(CommitSeq(4)));
    }

    #[test]
    fn moving_fork_point_preserves_older_version_snapshots() {
        let (mut kv, main) = setup();
        let opts = CreateOptions::default();
        let feat = ops::create(&mut kv, &ctx(2), "feat", &CreateSource::branch("main"), &opts).unwrap();
        let initial_fork = feat.fork.clone().expect("fork recorded at create");
        ops::advance_head(&mut kv, &ctx(3), &feat.id, 1, 5, PageId(15)).unwrap();

        // Simulate snapshots written by an older version without a stored fork point:
        // one taken after the fork (must keep `initial_fork`), one older than the fork
        // (must stay `None`), and one inherited (must stay `None` so it still forks from itself).
        let mut rec = load(&kv, &feat.id);
        rec.snapshots.push(NamedSnapshot {
            label: "old-after".into(),
            root: PageId(15),
            created_seq: CommitSeq(3),
            created_unix_ms: 1_003,
            kind: SnapshotKind::User,
            fork: None,
        });
        rec.snapshots.push(NamedSnapshot {
            label: "old-before".into(),
            root: PageId(12),
            created_seq: CommitSeq(1),
            created_unix_ms: 1_001,
            kind: SnapshotKind::User,
            fork: None,
        });
        rec.snapshots.push(NamedSnapshot {
            label: "old-inherited".into(),
            root: PageId(10),
            created_seq: CommitSeq(3),
            created_unix_ms: 1_003,
            kind: SnapshotKind::Inherited,
            fork: None,
        });
        directory::store_record(&mut kv, &rec).unwrap();

        // Advance main and reset `feat` to parent, moving `feat.fork` forward to seq 5.
        set_main_root(&mut kv, &main, 4, 30);
        let name = BranchRef::name("feat");
        reset(&mut kv, &ctx(5), &name, &ResetTarget::Parent, &ResetOptions::default()).unwrap();
        let moved = load(&kv, &feat.id);
        assert_eq!(moved.fork.as_ref().map(|f| f.seq), Some(CommitSeq(5)));
        assert_eq!(moved.snapshot("old-after").unwrap().fork, Some(initial_fork.clone()));
        assert_eq!(moved.snapshot("old-before").unwrap().fork, None);
        assert_eq!(moved.snapshot("old-inherited").unwrap().fork, None);

        // Resetting back to the older snapshot must restore its original fork point.
        reset(&mut kv, &ctx(6), &name, &ResetTarget::Snapshot("old-after".into()), &ResetOptions::default()).unwrap();
        let restored = load(&kv, &feat.id);
        assert_eq!(restored.data_root, PageId(15));
        assert_eq!(restored.fork, Some(initial_fork));
    }

    #[test]
    fn reset_to_parent_errors() {
        let (mut kv, id) = setup();
        let err = reset(&mut kv, &ctx(2), &main_ref(), &ResetTarget::Parent, &ResetOptions::default()).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "branch \"main\" has no parent");

        ops::create(&mut kv, &ctx(3), "feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        // Tombstone the parent directly (its name index is left alone; only `feat` is resolved).
        let mut parent = load(&kv, &id);
        parent.state = BranchState::Deleted;
        parent.roots_retained = true;
        parent.deleted_at_seq = CommitSeq(4);
        directory::store_record(&mut kv, &parent).unwrap();
        let before = kv.clone();
        let err = reset(&mut kv, &ctx(5), &BranchRef::name("feat"), &ResetTarget::Parent, &ResetOptions::default())
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "parent of branch \"feat\" has been deleted");
        assert_eq!(kv.map, before.map);
    }

    #[test]
    fn reset_to_another_branch_copies_root() {
        let (mut kv, id) = setup();
        let other = ops::create(&mut kv, &ctx(2), "other", &CreateSource::branch("main"), &CreateOptions::default())
            .unwrap();
        set_main_root(&mut kv, &id, 3, 40);
        ops::advance_head(&mut kv, &ctx(4), &other.id, 1, 5, PageId(50)).unwrap();
        let rep = reset(
            &mut kv,
            &ctx(5),
            &main_ref(),
            &ResetTarget::Branch(BranchRef::name("other")),
            &ResetOptions::default(),
        )
        .unwrap();
        assert_eq!(rep.new_root, PageId(50));
        assert_eq!(load(&kv, &id).data_root, PageId(50));
        // Resetting to itself only bumps the generation.
        let rep = reset(
            &mut kv,
            &ctx(6),
            &main_ref(),
            &ResetTarget::Branch(BranchRef::Id(id)),
            &ResetOptions::default(),
        )
        .unwrap();
        assert_eq!(rep.previous_root, rep.new_root);
        assert_eq!(load(&kv, &id).generation, 3);
    }

    #[test]
    fn snapshot_limit_is_54000() {
        let (mut kv, _) = setup();
        for i in 0..MAX_SNAPSHOTS_PER_BRANCH {
            create_snapshot(&mut kv, &ctx(2), &main_ref(), &format!("s{i}")).unwrap();
        }
        let err = create_snapshot(&mut kv, &ctx(3), &main_ref(), "one-too-many").unwrap_err();
        assert_eq!(err.sqlstate.code(), "54000");
        assert_eq!(err.detail.as_deref(), Some("The limit is 1024."));
        let before = kv.clone();
        let opts = ResetOptions { recovery_snapshot: Some("recovery".into()) };
        let err = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s0".into()), &opts).unwrap_err();
        assert_eq!(err.sqlstate.code(), "54000");
        assert_eq!(kv.map, before.map);
    }

    #[test]
    fn failed_reset_leaves_directory_unchanged() {
        let (mut kv, _) = setup();
        let before = kv.clone();
        let err = reset(
            &mut kv,
            &ctx(2),
            &main_ref(),
            &ResetTarget::Snapshot("missing".into()),
            &ResetOptions { recovery_snapshot: Some("rec".into()) },
        )
        .unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "snapshot \"missing\" of branch \"main\" does not exist");
        assert_eq!(kv.map, before.map);
    }

    #[test]
    fn reset_unknown_branch_is_42704() {
        let (mut kv, _) = setup();
        let err = reset(
            &mut kv,
            &ctx(2),
            &BranchRef::name("nope"),
            &ResetTarget::Parent,
            &ResetOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
    }

    #[test]
    fn history_entry_roundtrip_and_strict_decode() {
        let id = BranchId([0x42; 16]);
        let e = HistoryEntry {
            branch: id,
            commit_seq: CommitSeq(7),
            time_us: 1_700_000_000_123_456,
            data_root: PageId(19),
            extra_databases: vec![DatabaseRoot { db_oid: 16384, root: PageId(20) }],
        };
        let key = e.key();
        let val = e.encode_value().unwrap();
        assert_eq!(key.len(), HISTORY_KEY_LEN);
        assert_eq!(HistoryEntry::decode_key_value(&key, &val).unwrap(), e);
        assert_eq!(e.live_roots().len(), 2);

        // Truncated, trailing, wrong version, bad oid 5, malformed key all fail with XX001.
        assert_eq!(HistoryEntry::decode_key_value(&key, &val[..val.len() - 1]).unwrap_err().sqlstate.code(), "XX001");
        let mut extra = val.clone();
        extra.push(0);
        assert_eq!(HistoryEntry::decode_key_value(&key, &extra).unwrap_err().sqlstate.code(), "XX001");
        let mut bad_ver = val.clone();
        bad_ver[0] = 9;
        assert_eq!(HistoryEntry::decode_key_value(&key, &bad_ver).unwrap_err().sqlstate.code(), "XX001");
        assert_eq!(HistoryEntry::decode_key_value(b"Hshort", &val).unwrap_err().sqlstate.code(), "XX001");

        let mut bad_oid = e.clone();
        bad_oid.extra_databases = vec![DatabaseRoot { db_oid: POSTGRES_DATABASE_OID, root: PageId(1) }];
        assert!(bad_oid.encode_value().is_err());
    }

    #[test]
    fn timestamp_requires_offset_and_lsn_roundtrips() {
        let t_utc = parse_timestamp_with_offset("2026-12-23 10:14:05+00").unwrap();
        let t_z = parse_timestamp_with_offset("2026-12-23T10:14:05.000000Z").unwrap();
        let t_pos = parse_timestamp_with_offset("2026-12-23T12:14:05+02:00").unwrap();
        assert_eq!(t_utc, t_z);
        assert_eq!(t_utc, t_pos);
        assert_eq!(format_unix_us_rfc3339(t_utc), "2026-12-23T10:14:05.000000+00:00");

        // Bare timestamp without offset is rejected with 22007.
        let err = parse_timestamp_with_offset("2026-12-23 10:14:05").unwrap_err();
        assert_eq!(err.sqlstate.code(), "22007");

        let lsn = commit_seq_to_lsn(CommitSeq(0x1A));
        assert_eq!(lsn, 0x1A * 4096);
        assert_eq!(format_lsn(lsn), "0/1A000");
        assert_eq!(parse_lsn("0/1A000").unwrap(), lsn);
        assert_eq!(lsn_to_commit_seq(lsn), CommitSeq(0x1A));
    }

    #[test]
    fn advance_head_writes_monotonic_history_and_supports_branch_and_reset_at() {
        let (mut kv, id) = setup();
        let base_us = 1_700_000_000_000_000u64;
        // Clock moves backwards between commit 2 and 3; timestamp must still be prev + 1us.
        let (_, h2) = advance_head_with_history(&mut kv, &ctx(2), &id, 1, 5, PageId(20), base_us).unwrap();
        let (_, h3) = advance_head_with_history(&mut kv, &ctx(3), &id, 1, 5, PageId(30), base_us - 500).unwrap();
        let (_, h4) = advance_head_with_history(&mut kv, &ctx(4), &id, 1, 5, PageId(40), base_us + 100).unwrap();
        assert_eq!(h2.time_us, base_us);
        assert_eq!(h3.time_us, base_us + 1);
        assert_eq!(h4.time_us, base_us + 100);

        // Before oldest retained entry errors naming the oldest time (no nearest match).
        let err = directory::lookup_history_at_time(&kv, &id, "main", base_us - 1).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert!(err.message.contains(&format_unix_us_rfc3339(base_us)), "{}", err.message);

        // Lookup returns last commit at or before T.
        assert_eq!(directory::lookup_history_at_time(&kv, &id, "main", base_us + 50).unwrap().commit_seq, CommitSeq(3));

        // Branch create --at LSN.
        let (look, _) = create_branch_at(
            &mut kv,
            &ctx(5),
            "look",
            &main_ref(),
            &HistoryTarget::Lsn(commit_seq_to_lsn(CommitSeq(2))),
            &CreateOptions::default(),
        )
        .unwrap();
        assert_eq!(look.data_root, PageId(20));

        // Reset --at with recovery snapshot keeps old head.
        let opts = ResetOptions { recovery_snapshot: Some("undo-1".into()) };
        let (rep, new_h) = reset_at(&mut kv, &ctx(6), &main_ref(), &HistoryTarget::TimeUs(base_us + 1), &opts, base_us + 200).unwrap();
        assert_eq!(rep.previous_root, PageId(40));
        assert_eq!(rep.new_root, PageId(30));
        assert_eq!(rep.recovery_snapshot.as_deref(), Some("undo-1"));
        assert_eq!(rep.branch.snapshot("undo-1").unwrap().root, PageId(40));
        assert_eq!(new_h.data_root, PageId(30));
        assert_eq!(new_h.commit_seq, CommitSeq(6));
    }

    #[test]
    fn retention_enforces_floor_window_size_and_emergency_purge() {
        let (mut kv, id) = setup();
        let now = 200_000_000_000u64;
        let hour = 3_600_000_000u64;
        // 30h ago (expired by 24h window), 2h ago (eligible for size/disk pressure), 5m ago (protected by 10m floor), now (head).
        advance_head_with_history(&mut kv, &ctx(2), &id, 1, 5, PageId(10), now - 30 * hour).unwrap();
        advance_head_with_history(&mut kv, &ctx(3), &id, 1, 5, PageId(20), now - 2 * hour).unwrap();
        advance_head_with_history(&mut kv, &ctx(4), &id, 1, 5, PageId(30), now - 5 * 60 * 1_000_000).unwrap();
        advance_head_with_history(&mut kv, &ctx(5), &id, 1, 5, PageId(40), now).unwrap();

        let policy = HistoryPolicy {
            window_us: 24 * hour,
            max_size_bytes: 1_000,
            floor_us: 1, // must be clamped to 10 minutes
            enabled: true,
        };
        assert_eq!(policy.effective_floor_us(), HISTORY_FLOOR_US);

        let rep = trim_history(&mut kv, &policy, now, 900, false).unwrap();
        assert_eq!(rep.reason, TrimReason::Time);
        assert_eq!(rep.removed_entries, 1);
        assert_eq!(rep.floor_protected_entries, 2);
        assert!(rep.warnings.iter().any(|w| w.contains("90%")));

        // Size cap + disk pressure still cannot remove entries inside the 10-minute floor.
        let rep2 = trim_history(&mut kv, &policy, now, 5_000, true).unwrap();
        assert_eq!(rep2.reason, TrimReason::Size);
        assert_eq!(rep2.removed_entries, 1); // only commit 3 (2h ago); commits 4 and 5 stay!
        assert_eq!(directory::list_history(&kv, &id).unwrap().len(), 2);

        let rep3 = trim_history(&mut kv, &policy, now, 5_000, true).unwrap();
        assert_eq!(rep3.removed_entries, 0);
        assert_eq!(rep3.floor_protected_entries, 2);

        // Emergency purge --before T explicitly bypasses the 10-minute floor with a warning.
        let purge = purge_history_before(&mut kv, Some(&id), now, now).unwrap();
        assert_eq!(purge.removed_entries, 1); // removes commit 4; keeps branch head commit 5
        assert!(purge.bypassed_floor);
        assert!(purge.warning.contains("bypassed the 10-minute floor"));
        assert_eq!(directory::list_history(&kv, &id).unwrap().len(), 1);
    }

    #[test]
    fn diff_roots_populates_extra_databases_and_retains_br06_only_for_snapshot() {
        use pgarbor_storage::{Container, MemVfs, SyncMode};
        use std::path::Path;
        use std::sync::Arc;

        let opts = pgarbor_storage::CreateOptions { sync: SyncMode::Off, page_size: 4096, ..Default::default() };
        let c = Container::create_with(Arc::new(MemVfs::new()), Path::new("d.pga"), &opts).unwrap();
        let mgr = crate::manager::BranchManager::open(c).unwrap();

        // Add an extra database root on main, then fork feat from main.
        let extra_main = DatabaseRoot { db_oid: 16400, root: PageId(101) };
        let extra_feat = DatabaseRoot { db_oid: 16400, root: PageId(202) };
        let extra_only_feat = DatabaseRoot { db_oid: 16401, root: PageId(303) };

        let mut main = mgr.get(&BranchRef::name("main")).unwrap();
        main.extra_databases.push(extra_main);
        let mut txn = mgr.container().begin_write().unwrap();
        let mut bkey = vec![b'B'];
        bkey.extend_from_slice(main.id.as_bytes());
        let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
        txn.set_directory_root(dir_root);
        txn.commit().unwrap();

        mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
        let mut feat = mgr.get(&BranchRef::name("feat")).unwrap();
        feat.extra_databases = vec![extra_feat, extra_only_feat];
        let mut txn = mgr.container().begin_write().unwrap();
        let mut bkey = vec![b'B'];
        bkey.extend_from_slice(feat.id.as_bytes());
        let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &feat.encode().unwrap()).unwrap().root;
        txn.set_directory_root(dir_root);
        txn.commit().unwrap();

        // ForkPoint diff populates head and base extra_databases without BR-06.
        let fp = diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::ForkPoint).unwrap();
        assert_eq!(fp.head_extra_databases, vec![extra_feat, extra_only_feat]);
        assert_eq!(fp.base_extra_databases, vec![extra_main]);

        // Branch diff populates head and base extra_databases without BR-06.
        let br = diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::Branch(BranchRef::name("main"))).unwrap();
        assert_eq!(br.head_extra_databases, vec![extra_feat, extra_only_feat]);
        assert_eq!(br.base_extra_databases, vec![extra_main]);

        // Snapshot diff retains BR-06 when extra_databases is non-empty.
        mgr.create_snapshot(&BranchRef::name("feat"), "s1").unwrap();
        let err = match diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::Snapshot("s1".into())) {
            Ok(_) => panic!("expected BR-06 for multi-db snapshot diff"),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(err.detail.as_deref().unwrap_or("").contains("BR-06"));
    }
}
