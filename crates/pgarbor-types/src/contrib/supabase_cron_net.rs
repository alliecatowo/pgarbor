//! `pg_cron` schedule parsing/matching and `pg_net` URL/timeout helpers, split from [`super`].
use pgarbor_common::Result;

use super::{invalid_param, invalid_text};

// ---------------------------------------------------------------------------
// pg_cron 5-field schedule parser & validator
// ---------------------------------------------------------------------------

/// Parsed 5-field cron schedule (minute, hour, day-of-month, month, day-of-week)
/// or sub-minute interval (`1..=59 seconds`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronSchedule {
    Seconds(u8),
    Fields {
        minutes: Vec<bool>, // len 60
        hours: Vec<bool>,   // len 24
        dom: Vec<bool>,     // len 32 (1..=31)
        months: Vec<bool>,  // len 13 (1..=12)
        dow: Vec<bool>,     // len 7 (0..=6, Sun=0)
    },
}

fn parse_named_value(tok: &str, min: u32, max: u32, names: &[(&str, u32)]) -> Result<u32> {
    if let Ok(n) = tok.parse::<u32>() {
        if n < min || n > max {
            return Err(invalid_param(format!("invalid cron schedule value \"{tok}\" (expected {min}..={max})")));
        }
        return Ok(n);
    }
    let upper = tok.to_ascii_uppercase();
    for &(name, val) in names {
        if upper == name {
            return Ok(val);
        }
    }
    Err(invalid_param(format!("invalid cron schedule token \"{tok}\"")))
}

fn parse_cron_field(field: &str, min: u32, max: u32, len: usize, names: &[(&str, u32)], fold_dow: bool) -> Result<Vec<bool>> {
    if field.is_empty() {
        return Err(invalid_param("invalid cron schedule: empty field"));
    }
    let mut bits = vec![false; len];
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let st = s
                    .parse::<u32>()
                    .map_err(|_| invalid_param(format!("invalid cron step \"{s}\"")))?;
                if st == 0 || st > max.saturating_add(1) {
                    return Err(invalid_param(format!("invalid cron step \"{s}\"")));
                }
                (r, st)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((lo, hi)) = range_part.split_once('-') {
            let s = parse_named_value(lo, min, max, names)?;
            let e = parse_named_value(hi, min, max, names)?;
            if s > e {
                return Err(invalid_param(format!("invalid cron range \"{range_part}\"")));
            }
            (s, e)
        } else {
            let s = parse_named_value(range_part, min, max, names)?;
            let e = if part.contains('/') { max } else { s };
            (s, e)
        };
        let mut cur = start;
        while cur <= end {
            let idx = if fold_dow && cur == 7 { 0 } else { cur as usize };
            if let Some(slot) = bits.get_mut(idx) {
                *slot = true;
            }
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    Ok(bits)
}

const MONTH_NAMES: &[(&str, u32)] = &[
    ("JAN", 1), ("FEB", 2), ("MAR", 3), ("APR", 4), ("MAY", 5), ("JUN", 6),
    ("JUL", 7), ("AUG", 8), ("SEP", 9), ("OCT", 10), ("NOV", 11), ("DEC", 12),
];

const DOW_NAMES: &[(&str, u32)] = &[
    ("SUN", 0), ("MON", 1), ("TUE", 2), ("WED", 3), ("THU", 4), ("FRI", 5), ("SAT", 6),
];

/// Validate and parse a `pg_cron` schedule string.
pub fn parse_cron_schedule(raw: &str) -> Result<CronSchedule> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_param("invalid schedule: schedule must not be empty"));
    }
    // Named shortcuts.
    let expanded = match trimmed.to_ascii_lowercase().as_str() {
        "@yearly" | "@annually" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" | "@midnight" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        other => {
            if let Some(num) = other
                .strip_suffix("seconds")
                .or_else(|| other.strip_suffix("second"))
            {
                let secs = num
                    .trim()
                    .parse::<u8>()
                    .map_err(|_| invalid_param(format!("invalid schedule \"{raw}\"")))?;
                if !(1..=59).contains(&secs) {
                    return Err(invalid_param(format!(
                        "invalid schedule \"{raw}\": interval must be between 1 and 59 seconds"
                    )));
                }
                return Ok(CronSchedule::Seconds(secs));
            }
            trimmed
        }
    };

    let fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(invalid_param(format!(
            "invalid schedule \"{raw}\": expected 5 fields (minute hour day-of-month month day-of-week)"
        )));
    }
    let minutes = parse_cron_field(fields[0], 0, 59, 60, &[], false)?;
    let hours = parse_cron_field(fields[1], 0, 23, 24, &[], false)?;
    let dom = parse_cron_field(fields[2], 1, 31, 32, &[], false)?;
    let months = parse_cron_field(fields[3], 1, 12, 13, MONTH_NAMES, false)?;
    let dow = parse_cron_field(fields[4], 0, 7, 7, DOW_NAMES, true)?;
    Ok(CronSchedule::Fields { minutes, hours, dom, months, dow })
}

impl CronSchedule {
    /// True when the given Unix timestamp (UTC seconds) matches this schedule.
    pub fn matches_unix(&self, unix_secs: i64) -> bool {
        match self {
            CronSchedule::Seconds(n) => unix_secs.rem_euclid(i64::from(*n)) == 0,
            CronSchedule::Fields { minutes, hours, dom, months, dow } => {
                let days = unix_secs.div_euclid(86_400);
                let secs_of_day = unix_secs.rem_euclid(86_400);
                let hour = (secs_of_day / 3_600) as usize;
                let minute = ((secs_of_day % 3_600) / 60) as usize;
                let weekday = (days + 4).rem_euclid(7) as usize; // 1970-01-01 was Thursday (4)
                let (_, month, day) = civil_from_days(days);
                minutes.get(minute).copied().unwrap_or(false)
                    && hours.get(hour).copied().unwrap_or(false)
                    && dom.get(day as usize).copied().unwrap_or(false)
                    && months.get(month as usize).copied().unwrap_or(false)
                    && dow.get(weekday).copied().unwrap_or(false)
            }
        }
    }
}

/// Howard Hinnant's civil-from-days algorithm: returns `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(days_since_unix: i64) -> (i64, u32, u32) {
    let z = days_since_unix + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

// ---------------------------------------------------------------------------
// pg_net URL & query parameter helpers
// ---------------------------------------------------------------------------

fn pct_encode_component(input: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
}

/// Validate an `http://` or `https://` URL and append URL-encoded `params` JSON object pairs.
pub fn pg_net_build_url(url: &str, params_json: &str) -> Result<String> {
    if url.is_empty() {
        return Err(invalid_param("pg_net URL must not be empty"));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(invalid_param(format!(
            "pg_net URL \"{url}\" contains whitespace or control characters"
        )));
    }
    let rest = if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        &url[7..]
    } else if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        &url[8..]
    } else {
        return Err(invalid_param(format!(
            "unsupported pg_net URL scheme in \"{url}\": only http:// and https:// are allowed"
        )));
    };
    let host_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    if host_end == 0 {
        return Err(invalid_param(format!(
            "pg_net URL \"{url}\" is missing a host"
        )));
    }

    let params_val: serde_json::Value = serde_json::from_str(params_json)
        .map_err(|e| invalid_text(format!("invalid input syntax for type jsonb: {e}")))?;

    let mut query_parts = String::new();
    match params_val {
        serde_json::Value::Null => {}
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let v_str = match v {
                    serde_json::Value::Null => continue,
                    serde_json::Value::String(s) => s,
                    serde_json::Value::Bool(b) => if b { "true".to_owned() } else { "false".to_owned() },
                    serde_json::Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                if !query_parts.is_empty() {
                    query_parts.push('&');
                }
                pct_encode_component(&k, &mut query_parts);
                query_parts.push('=');
                pct_encode_component(&v_str, &mut query_parts);
            }
        }
        _ => {
            return Err(invalid_param(
                "pg_net params argument must be a JSON object",
            ));
        }
    }

    if query_parts.is_empty() {
        return Ok(url.to_owned());
    }

    let (base, fragment) = match url.find('#') {
        Some(idx) => (&url[..idx], Some(&url[idx..])),
        None => (url, None),
    };
    let mut out = String::with_capacity(url.len() + query_parts.len() + 1);
    out.push_str(base);
    if base.contains('?') {
        if !base.ends_with('?') && !base.ends_with('&') {
            out.push('&');
        }
    } else {
        out.push('?');
    }
    out.push_str(&query_parts);
    if let Some(frag) = fragment {
        out.push_str(frag);
    }
    Ok(out)
}

/// Validate that `timeout_milliseconds` is strictly positive.
pub fn pg_net_validate_timeout(timeout_ms: i32) -> Result<i32> {
    if timeout_ms <= 0 {
        return Err(invalid_param(format!(
            "pg_net timeout_milliseconds must be positive, got {timeout_ms}"
        )));
    }
    Ok(timeout_ms)
}
