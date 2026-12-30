//! Archive command validation, recovery target parsing, and lineage divergence checks.

use super::{SourceIdentity, WriterId};
use pgarbor_common::{DatabaseUuid, PgError, Result, SqlState};

/// Known PostgreSQL physical backup/archive tools refused in `archive_command` (SQLSTATE `0A000`).
const REFUSED_ARCHIVE_TOOLS: &[&str] = &[
    "pgbackrest",
    "wal-g",
    "wal-e",
    "barman",
    "barman-wal-archive",
    "pg_basebackup",
    "pg_receivewal",
    "pg_receivexlog",
    "pg_archivecleanup",
    "pg_rewind",
    "pg_probackup",
    "pghoard",
    "repmgr",
    "patroni",
];

// ---------------------------------------------------------------------------------------------
// Archive command safety check (refuse known PostgreSQL physical archive tools)
// ---------------------------------------------------------------------------------------------

/// Validate `archive_command`, refusing known PostgreSQL physical archive/backup tools with
/// SQLSTATE `0A000`.
pub fn check_archive_command(cmd: &str) -> Result<()> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    for segment in split_shell_segments(trimmed) {
        let mut tokens = split_shell_tokens(segment);
        // Skip leading environment variable assignments like `FOO=bar` and `env`/`sudo`/`exec`.
        let mut idx = 0usize;
        while idx < tokens.len() {
            let raw = strip_quotes(tokens[idx]);
            if is_env_assignment(raw) {
                idx += 1;
                continue;
            }
            let base = basename_lower(raw);
            if matches!(base.as_str(), "env" | "exec" | "nohup" | "nice" | "timeout") {
                idx += 1;
                continue;
            }
            if let Some(tool) = match_refused_tool(&base) {
                return Err(arc_refused_tool_error(tool));
            }
            break;
        }
        // Also scan remaining tokens for exact executable invocations (e.g. `sh -c "wal-g ..."`).
        for tok in tokens.drain(idx..) {
            let unquoted = strip_quotes(tok);
            let base = basename_lower(unquoted);
            if let Some(tool) = match_refused_tool(&base) {
                return Err(arc_refused_tool_error(tool));
            }
        }
    }
    Ok(())
}

fn arc_refused_tool_error(tool: &str) -> PgError {
    PgError::unimplemented(
        "ARC-01",
        format!("PostgreSQL physical archive tool \"{tool}\" is not supported in archive_command"),
    )
    .with_hint("PGArbor uses page-tail .pgarc archive segments. Use `pgarbor archive` instead.")
}

fn match_refused_tool(name: &str) -> Option<&'static str> {
    let stripped = name.strip_suffix(".exe").unwrap_or(name);
    REFUSED_ARCHIVE_TOOLS.iter().copied().find(|&t| t == stripped)
}

fn split_shell_segments(cmd: &str) -> Vec<&str> {
    cmd.split([';', '|', '&', '\n']).collect()
}

fn split_shell_tokens(seg: &str) -> Vec<&str> {
    seg.split_whitespace().collect()
}

fn strip_quotes(tok: &str) -> &str {
    let tok = tok.trim();
    if let Some(inner) = tok.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner;
    }
    if let Some(inner) = tok.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner;
    }
    tok
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn basename_lower(tok: &str) -> String {
    let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok);
    base.to_ascii_lowercase()
}

// ---------------------------------------------------------------------------------------------
// Target parsing helpers (LSN and ISO-8601 timestamp with offset)
// ---------------------------------------------------------------------------------------------

/// Parse a PostgreSQL LSN (`X/Y`, hex) or raw `u64` integer.
pub fn parse_lsn(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if let Some((hi_s, lo_s)) = trimmed.split_once('/') {
        let hi = u32::from_str_radix(hi_s.trim(), 16).map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })?;
        let lo = u32::from_str_radix(lo_s.trim(), 16).map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })?;
        Ok(((hi as u64) << 32) | lo as u64)
    } else {
        trimmed.parse::<u64>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid LSN value \"{trimmed}\""),
            )
        })
    }
}

/// Format a `u64` LSN in PostgreSQL `X/Y` uppercase hex notation.
pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", (lsn >> 32) as u32, lsn as u32)
}

/// Parse a Unix millisecond integer or an ISO-8601 timestamp WITH an explicit timezone offset
/// (`Z`, `+HH`, `+HH:MM`, `+HHMM`, `-HH:MM`, etc.). Bare local timestamps are refused.
pub fn parse_timestamp_unix_ms(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Ok(ms);
    }
    let bad = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid recovery target timestamp \"{trimmed}\""),
        )
        .with_hint("Use an explicit timezone offset, e.g. 2026-12-23T10:14:05+00:00 or Unix ms.")
    };
    // Accept both 'T' and ' ' between date and time.
    let (date_s, rest) = trimmed
        .split_once(['T', 't', ' '])
        .ok_or_else(bad)?;
    let mut date_parts = date_s.split('-');
    let year: i64 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let month: u32 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let day: u32 = date_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(bad());
    }
    let (time_s, offset_secs) = split_time_and_offset(rest).ok_or_else(bad)?;
    let mut time_parts = time_s.split(':');
    let hour: u64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let min: u64 = time_parts.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let sec_part = time_parts.next().ok_or_else(bad)?;
    if time_parts.next().is_some() || hour > 23 || min > 59 {
        return Err(bad());
    }
    let (sec_s, frac_ms) = match sec_part.split_once('.') {
        Some((s_str, frac_str)) => {
            let mut ms = 0u64;
            let mut place = 100u64;
            for b in frac_str.bytes() {
                if !b.is_ascii_digit() {
                    return Err(bad());
                }
                if place > 0 {
                    ms += (b - b'0') as u64 * place;
                    place /= 10;
                }
            }
            (s_str, ms)
        }
        None => (sec_part, 0u64),
    };
    let sec: u64 = sec_s.parse().map_err(|_| bad())?;
    if sec > 59 {
        return Err(bad());
    }
    let days = days_from_civil(year, month, day);
    let max_day = days_in_month(year, month);
    if day > max_day {
        return Err(bad());
    }
    let total_secs = days
        .checked_mul(86_400)
        .and_then(|d| d.checked_add((hour * 3600 + min * 60 + sec) as i64))
        .and_then(|t| t.checked_sub(offset_secs))
        .ok_or_else(bad)?;
    if total_secs < 0 {
        return Err(bad());
    }
    (total_secs as u64)
        .checked_mul(1000)
        .and_then(|m| m.checked_add(frac_ms))
        .ok_or_else(bad)
}

fn split_time_and_offset(s: &str) -> Option<(&str, i64)> {
    if let Some(t) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((t, 0));
    }
    let sign_pos = s.rfind(['+', '-'])?;
    let (time_s, off_s) = s.split_at(sign_pos);
    let sign: i64 = if off_s.starts_with('+') { 1 } else { -1 };
    let rest = &off_s[1..];
    let (hh, mm): (i64, i64) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if rest.len() == 2 {
        (rest.parse().ok()?, 0)
    } else if rest.len() == 4 {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else {
        return None;
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some((time_s, sign * (hh * 3600 + mm * 60)))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's exact civil date to days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------------------------
// Divergence check
// ---------------------------------------------------------------------------------------------

/// Verify that `source` can safely extend a backup or archive segment recorded with `base`.
///
/// Fails with SQLSTATE `55000` (`OBJECT_NOT_IN_PREREQUISITE_STATE`) if:
/// - `db_uuid` differs,
/// - `page_generation` differs (e.g. compaction occurred),
/// - `source.commit_seq < base_commit_seq` (restored/rewound source), or
/// - `source` does not list `(base_writer_id, base_commit_seq)` in its writer lineage.
pub fn validate_lineage(
    source: &SourceIdentity,
    base_db_uuid: DatabaseUuid,
    base_page_generation: u64,
    base_writer_id: &WriterId,
    base_commit_seq: u64,
) -> Result<()> {
    if source.db_uuid != base_db_uuid {
        return Err(diverged_error(
            "source database UUID differs from base backup",
            "Take a full backup for the new database.",
        ));
    }
    if source.page_generation != base_page_generation {
        return Err(diverged_error(
            format!(
                "source page generation {} differs from base page generation {} (container was compacted or re-identified)",
                source.page_generation, base_page_generation
            ),
            "Take a full backup after compaction.",
        ));
    }
    if source.commit_seq < base_commit_seq {
        return Err(diverged_error(
            format!(
                "source commit sequence {} is behind base commit sequence {} (source appears restored or rewound)",
                source.commit_seq, base_commit_seq
            ),
            "Take a full backup from the restored database.",
        ));
    }
    if !source.covers_writer_at(base_writer_id, base_commit_seq) {
        return Err(diverged_error(
            format!(
                "source lineage does not contain writer {} at commit {} (source diverged)",
                base_writer_id.to_hex(),
                base_commit_seq
            ),
            "Take a full backup to establish a new backup lineage.",
        ));
    }
    Ok(())
}

pub(super) fn diverged_error(reason: impl Into<String>, hint: &str) -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, reason.into()).with_hint(hint)
}
