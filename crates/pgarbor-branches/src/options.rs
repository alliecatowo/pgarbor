//! Option and selector types for branch operations. CONTRACT. Data only, fully implemented.
use pgarbor_common::{BranchId, PgError, Result, SqlState};
use pgarbor_storage::{SyncMode, VerifyLevel};
use serde::{Deserialize, Serialize};
use std::fmt;

// CONTRACT
/// How a caller names a branch. Names resolve through the `N` index (active branches only);
/// ids resolve through the `B` record (an id of a deleted branch is reported as deleted).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BranchRef {
    Name(String),
    Id(BranchId),
}

impl BranchRef {
    pub fn name(n: impl Into<String>) -> BranchRef {
        BranchRef::Name(n.into())
    }
    pub fn id(id: BranchId) -> BranchRef {
        BranchRef::Id(id)
    }
}

impl From<&str> for BranchRef {
    fn from(s: &str) -> BranchRef {
        BranchRef::Name(s.to_string())
    }
}

impl From<BranchId> for BranchRef {
    fn from(id: BranchId) -> BranchRef {
        BranchRef::Id(id)
    }
}

impl fmt::Display for BranchRef {
    /// Name as-is, id in hyphenated form (used inside error messages: `branch "<this>"`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BranchRef::Name(n) => f.write_str(n),
            BranchRef::Id(id) => write!(f, "{id}"),
        }
    }
}

// CONTRACT
/// Where a new branch's data comes from. Both are O(1): the new record copies root pointers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateSource {
    /// The source branch's CURRENT committed head (all database roots). `parent` = source id.
    Branch(BranchRef),
    /// A named snapshot of a branch. `parent` = that branch's id.
    Snapshot { branch: BranchRef, label: String },
    /// The retained fork point of a branch: the state it was forked or last reset from (55000 when
    /// there is none). `parent` = that branch's id.
    ForkPoint(BranchRef),
}

impl CreateSource {
    pub fn branch(name: &str) -> CreateSource {
        CreateSource::Branch(BranchRef::name(name))
    }
}

// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateOptions {
    /// Copy the source branch's named snapshots into the new branch (default false: a new branch
    /// starts with no snapshots).
    pub copy_snapshots: bool,
    /// Fixed id (tests / import). `None` → random UUIDv4.
    pub id: Option<BranchId>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteOptions {
    /// Keep the tombstone's roots (data stays restorable with `restore` until purged). Default
    /// true ("no surprise destructive actions", RFC 001 §10). false = drop roots immediately;
    /// space is reclaimed by the next `compact`.
    pub retain: bool,
    /// Allow deleting the default branch (the default then becomes unset). Default false.
    pub allow_default: bool,
}

impl Default for DeleteOptions {
    fn default() -> Self {
        DeleteOptions { retain: true, allow_default: false }
    }
}

// CONTRACT
/// Which tombstones `purge_deleted` removes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PurgeFilter {
    /// Every deleted branch.
    All,
    /// Deleted branches whose `deleted_at_seq` is strictly below this commit.
    DeletedBefore(pgarbor_common::CommitSeq),
    /// One deleted branch.
    Id(BranchId),
}

// CONTRACT
/// Target of a reset (BRANCH-06). The branch's data roots are replaced by the target's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetTarget {
    /// One of this branch's own named snapshots.
    Snapshot(String),
    /// Another branch's current head (e.g. reset `feature` to `main`).
    Branch(BranchRef),
    /// The current head of this branch's parent (error 55000 `branch "<x>" has no parent` when
    /// `parent` is None or the parent is deleted).
    Parent,
    /// The state this branch started from (its retained fork point, amendment pgarbor-branches-05):
    /// only this branch's own changes are undone. Error 55000 when there is none to go back to.
    ForkPoint,
}

// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResetOptions {
    /// Save the pre-reset head as a named snapshot with this label (kind `ResetRecovery`) in the
    /// same commit. `None` = no recovery snapshot (the old head becomes garbage at next compact).
    pub recovery_snapshot: Option<String>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareOptions {
    /// Stop descending after this many differing keys have been counted (the report is then
    /// marked `truncated`). Default 10_000_000.
    pub max_differences: u64,
    /// Keep up to this many example differing keys per space (default 5).
    pub samples_per_space: usize,
    /// Also compute page-level shared/exclusive counts (a trace; O(pages of both trees)).
    pub include_pages: bool,
}

impl Default for CompareOptions {
    fn default() -> Self {
        CompareOptions { max_differences: 10_000_000, samples_per_space: 5, include_pages: true }
    }
}

// CONTRACT
/// `.pgabranch` creation options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HandleOptions {
    /// Replace an existing handle file (default false → 58P02 `file "<path>" already exists`).
    pub overwrite: bool,
    /// Store an absolute `db_path_hint` instead of a path relative to the handle's directory.
    pub absolute_db_path: bool,
}

/// Default expiry for `pgarbor run --ephemeral` branches (24 hours in ms).
pub const EPHEMERAL_EXPIRY_MS: u64 = 24 * 60 * 60 * 1000;
/// Default expiry for non-ephemeral `pgarbor run` branches (7 days in ms).
pub const RUN_EXPIRY_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Default history window used before purging expired deleted branches (24 hours in ms).
pub const DEFAULT_HISTORY_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

/// Inclusive TCP port range for per-branch listeners (`--branch-ports 5433-5532`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchPortRange {
    pub start: u16,
    pub end: u16,
}

impl BranchPortRange {
    pub fn new(start: u16, end: u16) -> Result<Self> {
        if start == 0 || start > end {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{start}-{end}\": expected 1 <= start <= end"),
            ));
        }
        Ok(BranchPortRange { start, end })
    }

    /// Parse `START-END` (e.g. `"5433-5532"`).
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        let (a, b) = trimmed.split_once('-').ok_or_else(|| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": expected START-END"),
            )
        })?;
        let start = a.trim().parse::<u16>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": bad start port \"{a}\""),
            )
        })?;
        let end = b.trim().parse::<u16>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": bad end port \"{b}\""),
            )
        })?;
        Self::new(start, end)
    }

    pub fn contains(&self, port: u16) -> bool {
        port >= self.start && port <= self.end
    }

    pub fn len(&self) -> usize {
        usize::from(self.end - self.start) + 1
    }

    pub fn is_empty(&self) -> bool {
        self.start > self.end
    }

    pub fn iter(&self) -> std::ops::RangeInclusive<u16> {
        self.start..=self.end
    }
}

impl fmt::Display for BranchPortRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start, self.end)
    }
}

/// Target point in history for `--at <timestamp|LSN>`.
/// Bare timestamps without an explicit timezone offset are rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtTarget {
    /// UTC timestamp in Unix microseconds.
    TimestampUnixMicros(i64),
    /// Logical sequence number (`commit_seq * 4096` until the redo log).
    Lsn(u64),
}

impl AtTarget {
    /// Parse either a PostgreSQL LSN (`X/Y` hex) or a timestamp with an explicit offset
    /// (`YYYY-MM-DD[ T]HH:MM:SS[.ffffff](Z|+HH:MM|-HH:MM|+HHMM|-HHMM|+HH|-HH)`).
    pub fn parse(input: &str) -> Result<Self> {
        let s = input.trim();
        if s.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "empty --at target: expected an LSN (X/Y) or a timestamp with timezone offset",
            ));
        }
        if let Some((hi_s, lo_s)) = s.split_once('/') {
            if hi_s.is_empty() || lo_s.is_empty() {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid input syntax for type pg_lsn: \"{s}\""),
                ));
            }
            let hi = u32::from_str_radix(hi_s, 16).map_err(|_| {
                PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid input syntax for type pg_lsn: \"{s}\""),
                )
            })?;
            let lo = u32::from_str_radix(lo_s, 16).map_err(|_| {
                PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid input syntax for type pg_lsn: \"{s}\""),
                )
            })?;
            return Ok(AtTarget::Lsn((u64::from(hi) << 32) | u64::from(lo)));
        }
        parse_timestamp_with_offset(s).map(AtTarget::TimestampUnixMicros)
    }

    pub fn format_lsn(lsn: u64) -> String {
        format!("{:X}/{:X}", lsn >> 32, lsn & 0xffff_ffff)
    }

    pub fn format_timestamp_utc(unix_us: i64) -> String {
        let secs = unix_us.div_euclid(1_000_000);
        let micros = unix_us.rem_euclid(1_000_000);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let hour = sod / 3600;
        let minute = (sod % 3600) / 60;
        let second = sod % 60;
        if micros == 0 {
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}+00")
        } else {
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}+00")
        }
    }
}

fn parse_digits(s: &str, expected: usize) -> Option<i64> {
    if s.len() != expected || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

fn parse_timestamp_with_offset(s: &str) -> Result<i64> {
    let bad = |reason: &str| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid timestamp \"{s}\": {reason}"),
        )
    };
    if s.len() < 20 {
        return Err(bad("expected YYYY-MM-DD HH:MM:SS[+-HH[:MM]|Z] with an explicit timezone offset"));
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b' ' && b[10] != b'T') || b[13] != b':' || b[16] != b':' {
        return Err(bad("expected YYYY-MM-DD HH:MM:SS[+-HH[:MM]|Z]"));
    }
    let year = parse_digits(&s[0..4], 4).ok_or_else(|| bad("bad year"))?;
    let month = parse_digits(&s[5..7], 2).ok_or_else(|| bad("bad month"))?;
    let day = parse_digits(&s[8..10], 2).ok_or_else(|| bad("bad day"))?;
    let hour = parse_digits(&s[11..13], 2).ok_or_else(|| bad("bad hour"))?;
    let minute = parse_digits(&s[14..16], 2).ok_or_else(|| bad("bad minute"))?;
    let second = parse_digits(&s[17..19], 2).ok_or_else(|| bad("bad second"))?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(bad("date out of range"));
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return Err(bad("time out of range"));
    }
    let mut rest = &s[19..];
    let mut micros: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 || digits_len > 6 {
            return Err(bad("fractional seconds must have 1 to 6 digits"));
        }
        let frac = parse_digits(&after_dot[..digits_len], digits_len).ok_or_else(|| bad("bad fractional seconds"))?;
        let scale = 10_i64.pow((6 - digits_len) as u32);
        micros = frac * scale;
        rest = &after_dot[digits_len..];
    }
    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.is_empty() {
        return Err(bad("an explicit timezone offset (e.g. +00, -07:00, Z) is required"));
    } else {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return Err(bad("an explicit timezone offset (e.g. +00, -07:00, Z) is required")),
        };
        let tz = &rest[1..];
        let (tz_h, tz_m) = match tz.len() {
            2 => (parse_digits(tz, 2).ok_or_else(|| bad("bad timezone hour"))?, 0),
            4 => (
                parse_digits(&tz[0..2], 2).ok_or_else(|| bad("bad timezone hour"))?,
                parse_digits(&tz[2..4], 2).ok_or_else(|| bad("bad timezone minute"))?,
            ),
            5 if tz.as_bytes()[2] == b':' => (
                parse_digits(&tz[0..2], 2).ok_or_else(|| bad("bad timezone hour"))?,
                parse_digits(&tz[3..5], 2).ok_or_else(|| bad("bad timezone minute"))?,
            ),
            _ => return Err(bad("bad timezone offset")),
        };
        if !(0..=15).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return Err(bad("timezone offset out of range"));
        }
        sign * (tz_h * 3600 + tz_m * 60)
    };
    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)
        .and_then(|d| d.checked_add(hour * 3600 + minute * 60 + second))
        .ok_or_else(|| bad("timestamp out of range"))?;
    let utc_secs = local_secs.checked_sub(offset_secs).ok_or_else(|| bad("timestamp out of range"))?;
    utc_secs
        .checked_mul(1_000_000)
        .and_then(|u| u.checked_add(micros))
        .ok_or_else(|| bad("timestamp out of range"))
}

/// Parse a duration string like `"30s"`, `"15m"`, `"24h"`, `"7d"`, or `"2w"` into milliseconds.
pub fn parse_duration_ms(spec: &str) -> Result<u64> {
    let s = spec.trim();
    let bad = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid duration \"{spec}\": expected positive integer followed by s, m, h, d, or w"),
        )
    };
    if s.len() < 2 {
        return Err(bad());
    }
    let (num_s, unit) = s.split_at(s.len() - 1);
    let n = num_s.parse::<u64>().map_err(|_| bad())?;
    if n == 0 {
        return Err(bad());
    }
    let mult: u64 = match unit {
        "s" | "S" => 1_000,
        "m" | "M" => 60 * 1_000,
        "h" | "H" => 60 * 60 * 1_000,
        "d" | "D" => 24 * 60 * 60 * 1_000,
        "w" | "W" => 7 * 24 * 60 * 60 * 1_000,
        _ => return Err(bad()),
    };
    n.checked_mul(mult).ok_or_else(bad)
}

/// Where authentication should verify a role's password, LOGIN flag, and existence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchRoleSource {
    /// Role was inherited from the branch's fork: authenticate against the default branch's current record.
    DefaultBranch,
    /// Role was created locally on this branch: authenticate against the branch's own record.
    BranchLocal,
}

/// Optional per-branch developer-experience metadata stored under directory key `Mdx:<branch_id>`.
/// Stored in the existing `M` metadata namespace so older readers preserve and ignore it cleanly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchDxMeta {
    /// Explicit protection override. `None` protects the default branch and leaves others unprotected.
    #[serde(default)]
    pub protected: Option<bool>,
    /// Stable recorded listener port assigned from `--branch-ports`.
    #[serde(default)]
    pub port: Option<u16>,
    /// True when the branch was created from a past point (`--at`).
    #[serde(default)]
    pub from_past: bool,
    /// True when a past-time branch was explicitly created with `--open-to-roles`.
    #[serde(default)]
    pub open_to_roles: bool,
    /// True when created by `pgarbor run --ephemeral`.
    #[serde(default)]
    pub ephemeral: bool,
    /// Unix ms after which an expired active branch may be deleted by the sweep.
    #[serde(default)]
    pub expires_unix_ms: Option<u64>,
    /// Unix ms after which a deleted expired branch tombstone may be purged by the sweep.
    #[serde(default)]
    pub purge_after_unix_ms: Option<u64>,
    /// Unix ms of the last recorded client connection to this branch.
    #[serde(default)]
    pub last_connected_unix_ms: Option<u64>,
    /// Role OIDs present at fork time (authenticated against the default branch's current record).
    #[serde(default)]
    pub inherited_role_oids: Vec<u32>,
}

// CONTRACT
/// `pgarbor branch detach --strategy` (RFC 001 §4.2, amended by branches-dx-ports-auth).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DetachStrategy {
    /// Try a filesystem reflink clone + logical prune; fall back to a streaming copy export
    /// (reporting the fallback reason).
    Auto,
    /// Reflink or fail with 0A000 `reflink cloning is not supported for "<path>"`.
    ReflinkRequired,
    /// Always the streaming compact export copying only reachable current pages (default).
    #[default]
    Copy,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachOptions {
    pub strategy: DetachStrategy,
    /// Branch name inside the new file (default "main").
    pub target_name: String,
    /// Carry the branch's named snapshots into the new file (default false).
    pub include_snapshots: bool,
    /// Carry planner statistics rows into the new file (default true; false for `--no-statistics`).
    pub include_statistics: bool,
    /// Replace an existing destination (default false → 58P02).
    pub overwrite: bool,
    pub sync: SyncMode,
    /// Page size for copy exports (`None` = source page size). Reflink always keeps the source's.
    pub page_size: Option<u32>,
    /// After a reflink clone + logical prune, also `compact()` the new file. Compaction rewrites
    /// every page, which defeats extent sharing, so the default is false (dead pages stay in the
    /// clone until the user compacts it; the report says how many).
    pub compact_after_reflink: bool,
    /// Verification level of the reopen-before-success check (default Full).
    pub verify: VerifyLevel,
    /// The container's Vfs is the real OS file system (`OsVfs`), so a reflink may be attempted
    /// on `container.path()`. Default FALSE (safe: never reflink a real file that merely shares a
    /// path with a MemVfs/FaultVfs container). Callers that know set it: pgarbor-core/pgarbor via
    /// `EngineOptions::vfs.is_none()`, the CLI always (it opens real files).
    pub os_filesystem: bool,
    /// Fixed ids for deterministic tests (`None` → random).
    pub new_db_uuid: Option<pgarbor_common::DatabaseUuid>,
    pub new_branch_id: Option<BranchId>,
}

impl Default for DetachOptions {
    fn default() -> Self {
        DetachOptions {
            strategy: DetachStrategy::Copy,
            target_name: "main".to_string(),
            include_snapshots: false,
            include_statistics: true,
            overwrite: false,
            sync: SyncMode::Full,
            page_size: None,
            compact_after_reflink: false,
            verify: VerifyLevel::Full,
            os_filesystem: false,
            new_db_uuid: None,
            new_branch_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_range_parses_and_validates() {
        let r = BranchPortRange::parse("5433-5532").expect("range");
        assert_eq!(r.start, 5433);
        assert_eq!(r.end, 5532);
        assert_eq!(r.len(), 100);
        assert!(r.contains(5433) && r.contains(5532) && !r.contains(5432));
        assert!(BranchPortRange::parse("0-10").is_err());
        assert!(BranchPortRange::parse("5532-5433").is_err());
        assert!(BranchPortRange::parse("5433").is_err());
    }

    #[test]
    fn at_target_requires_offset_or_lsn() {
        assert_eq!(AtTarget::parse("0/1A2B3C").expect("lsn"), AtTarget::Lsn(0x1A2B3C));
        assert_eq!(AtTarget::format_lsn(0x1A2B3C), "0/1A2B3C");
        assert!(AtTarget::parse("2026-12-23 10:14:05").is_err());
        let t_utc = AtTarget::parse("2026-12-23 10:14:05+00").expect("utc");
        let t_off = AtTarget::parse("2026-12-23T12:14:05+02:00").expect("offset");
        let t_z = AtTarget::parse("2026-12-23T10:14:05Z").expect("z");
        assert_eq!(t_utc, t_off);
        assert_eq!(t_utc, t_z);
        if let AtTarget::TimestampUnixMicros(us) = t_utc {
            assert_eq!(AtTarget::format_timestamp_utc(us), "2026-12-23 10:14:05+00");
        }
        assert!(AtTarget::parse("2026-02-29 00:00:00Z").is_err());
        assert!(AtTarget::parse("2024-02-29 00:00:00Z").is_ok());
    }

    #[test]
    fn duration_parses_units() {
        assert_eq!(parse_duration_ms("30s").expect("s"), 30_000);
        assert_eq!(parse_duration_ms("24h").expect("h"), EPHEMERAL_EXPIRY_MS);
        assert_eq!(parse_duration_ms("7d").expect("d"), RUN_EXPIRY_MS);
        assert!(parse_duration_ms("0h").is_err());
        assert!(parse_duration_ms("5x").is_err());
    }
}
