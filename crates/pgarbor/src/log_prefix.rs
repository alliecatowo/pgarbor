//! Formatting for PostgreSQL `log_line_prefix` (PG 18.7 `utils/error/elog.c`: `log_line_prefix`).
//!
//! All time conversions are pure arithmetic over `pgarbor_types::datetime`, with zero platform
//! dependencies so the module remains 100% WASM-compatible.
use std::borrow::Cow;

use pgarbor_types::context::TimeZoneSetting;
use pgarbor_types::datetime::calendar::timestamp2tm;
use pgarbor_types::datetime::tz::{abbrev_at_utc, offset_at_utc, parse_timezone_setting};

/// Seconds between the Unix epoch (1970-01-01) and the PostgreSQL epoch (2000-01-01).
const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;

/// Maximum space padding width applied by `%<N>` / `%-<N>` escape specifiers.
const MAX_PAD_WIDTH: usize = 64;

/// Context values interpolated into a `log_line_prefix` template.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogPrefixContext<'a> {
    pub(crate) unix_ms: u64,
    pub(crate) tz: &'a str,
    pub(crate) pid: u32,
    pub(crate) user: &'a str,
    pub(crate) database: &'a str,
    pub(crate) app_name: &'a str,
    pub(crate) remote_host: &'a str,
    pub(crate) remote_host_port: &'a str,
    pub(crate) sqlstate: &'a str,
    pub(crate) backend_type: &'a str,
    pub(crate) is_session: bool,
}

fn needs_sanitize(raw: &str) -> bool {
    raw.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    })
}

/// Sanitize control, ANSI CSI/OSC, and bidi/line-separator characters in dynamic prefix fields.
pub(crate) fn sanitize_field(raw: &str) -> Cow<'_, str> {
    if !needs_sanitize(raw) {
        return Cow::Borrowed(raw);
    }
    Cow::Owned(crate::stmt_log::sanitize_debug_tree(raw.to_owned(), false))
}

fn push_padded(out: &mut String, value: &str, width: usize, left_align: bool) {
    if width == 0 {
        out.push_str(value);
        return;
    }
    let len = value.chars().count();
    let pad = width.saturating_sub(len);
    if left_align {
        out.push_str(value);
        for _ in 0..pad {
            out.push(' ');
        }
    } else {
        for _ in 0..pad {
            out.push(' ');
        }
        out.push_str(value);
    }
}

struct CachedTime {
    year: i32,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
    sec: i32,
    ms: u64,
    abbrev: String,
}

impl CachedTime {
    fn resolve(unix_ms: u64, tz: &str) -> Self {
        let secs = unix_ms / 1000;
        let ms = unix_ms % 1000;
        let pg_ts_us = i64::try_from(secs)
            .ok()
            .and_then(|s| s.checked_sub(PG_EPOCH_UNIX_SECS))
            .and_then(|s| s.checked_mul(1_000_000));
        if let Some(ts) = pg_ts_us {
            let setting = parse_timezone_setting(tz).unwrap_or(TimeZoneSetting::Utc);
            let (east, raw_abbrev) = match (offset_at_utc(&setting, ts), abbrev_at_utc(&setting, ts)) {
                (Ok(e), Ok(a)) => (e, a),
                _ => (0, "UTC".to_string()),
            };
            let west = east.checked_neg().unwrap_or(0);
            if let Ok(tm) = timestamp2tm(ts, Some(west)) {
                let abbrev = sanitize_field(&raw_abbrev).into_owned();
                return Self {
                    year: tm.year,
                    mon: tm.mon,
                    mday: tm.mday,
                    hour: tm.hour,
                    min: tm.min,
                    sec: tm.sec,
                    ms,
                    abbrev,
                };
            }
        }
        Self {
            year: 1970,
            mon: 1,
            mday: 1,
            hour: 0,
            min: 0,
            sec: 0,
            ms,
            abbrev: "UTC".to_string(),
        }
    }

    fn format(&self, with_ms: bool) -> String {
        if with_ms {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {}",
                self.year, self.mon, self.mday, self.hour, self.min, self.sec, self.ms, self.abbrev
            )
        } else {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}",
                self.year, self.mon, self.mday, self.hour, self.min, self.sec, self.abbrev
            )
        }
    }
}

/// Format a PG 18.7 `log_line_prefix` template using `ctx`.
///
/// Supports `%m`, `%t`, `%n`, `%p`, `%u`, `%d`, `%a`, `%h`, `%r`, `%e`, `%b`, `%q`, `%%`,
/// and optional alignment/width specifiers such as `%10u` or `%-10u` (width clamped to 64).
pub(crate) fn format_log_line_prefix(template: &str, ctx: &LogPrefixContext<'_>) -> String {
    if template.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(template.len().saturating_add(32));
    let mut chars = template.chars().peekable();
    let mut cached_time: Option<CachedTime> = None;

    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut left_align = false;
        if chars.peek() == Some(&'-') {
            left_align = true;
            let _ = chars.next();
        }
        let mut width: usize = 0;
        while let Some(&d) = chars.peek() {
            if let Some(digit) = d.to_digit(10) {
                width = width
                    .saturating_mul(10)
                    .saturating_add(digit as usize)
                    .min(MAX_PAD_WIDTH);
                let _ = chars.next();
            } else {
                break;
            }
        }
        let Some(spec) = chars.next() else {
            break;
        };
        match spec {
            '%' => out.push('%'),
            'q' => {
                if !ctx.is_session {
                    break;
                }
            }
            'm' => {
                let t = cached_time.get_or_insert_with(|| CachedTime::resolve(ctx.unix_ms, ctx.tz));
                push_padded(&mut out, &t.format(true), width, left_align);
            }
            't' => {
                let t = cached_time.get_or_insert_with(|| CachedTime::resolve(ctx.unix_ms, ctx.tz));
                push_padded(&mut out, &t.format(false), width, left_align);
            }
            'n' => {
                let secs = ctx.unix_ms / 1000;
                let ms = ctx.unix_ms % 1000;
                let val = format!("{secs}.{ms:03}");
                push_padded(&mut out, &val, width, left_align);
            }
            'p' => {
                let val = ctx.pid.to_string();
                push_padded(&mut out, &val, width, left_align);
            }
            'u' => {
                let val = sanitize_field(ctx.user);
                push_padded(&mut out, &val, width, left_align);
            }
            'd' => {
                let val = sanitize_field(ctx.database);
                push_padded(&mut out, &val, width, left_align);
            }
            'a' => {
                let val = sanitize_field(ctx.app_name);
                push_padded(&mut out, &val, width, left_align);
            }
            'h' => {
                let val = sanitize_field(ctx.remote_host);
                push_padded(&mut out, &val, width, left_align);
            }
            'r' => {
                let val = sanitize_field(ctx.remote_host_port);
                push_padded(&mut out, &val, width, left_align);
            }
            'e' => {
                let val = sanitize_field(ctx.sqlstate);
                push_padded(&mut out, &val, width, left_align);
            }
            'b' => {
                let val = sanitize_field(ctx.backend_type);
                push_padded(&mut out, &val, width, left_align);
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINTER_MS: u64 = 1_768_480_496_789; // 2026-01-15 12:34:56.789 UTC
    const SUMMER_MS: u64 = 1_784_118_896_789; // 2026-07-15 12:34:56.789 UTC

    fn sample_ctx<'a>(unix_ms: u64, tz: &'a str, is_session: bool) -> LogPrefixContext<'a> {
        LogPrefixContext {
            unix_ms,
            tz,
            pid: 42,
            user: "alice",
            database: "mydb",
            app_name: "psql",
            remote_host: "127.0.0.1",
            remote_host_port: "127.0.0.1(54321)",
            sqlstate: "22012",
            backend_type: "client backend",
            is_session,
        }
    }

    #[test]
    fn empty_template_and_literal_percent() {
        let ctx = sample_ctx(WINTER_MS, "UTC", true);
        assert_eq!(format_log_line_prefix("", &ctx), "");
        assert_eq!(format_log_line_prefix("100%% ok%", &ctx), "100% ok");
    }

    #[test]
    fn utc_and_non_utc_timestamps() {
        let utc = sample_ctx(WINTER_MS, "UTC", true);
        assert_eq!(format_log_line_prefix("%m", &utc), "2026-01-15 12:34:56.789 UTC");
        assert_eq!(format_log_line_prefix("%t", &utc), "2026-01-15 12:34:56 UTC");
        assert_eq!(format_log_line_prefix("%n", &utc), "1768480496.789");

        let ny_winter = sample_ctx(WINTER_MS, "America/New_York", true);
        assert_eq!(format_log_line_prefix("%m", &ny_winter), "2026-01-15 07:34:56.789 EST");

        let ny_summer = sample_ctx(SUMMER_MS, "America/New_York", true);
        assert_eq!(format_log_line_prefix("%m", &ny_summer), "2026-07-15 08:34:56.789 EDT");

        let tokyo = sample_ctx(WINTER_MS, "Asia/Tokyo", true);
        assert_eq!(format_log_line_prefix("%t", &tokyo), "2026-01-15 21:34:56 JST");

        let bad_tz = sample_ctx(WINTER_MS, "Invalid/Zone", true);
        assert_eq!(format_log_line_prefix("%m", &bad_tz), "2026-01-15 12:34:56.789 UTC");
    }

    #[test]
    fn all_escapes_and_q_cutoff() {
        let session = sample_ctx(WINTER_MS, "UTC", true);
        assert_eq!(
            format_log_line_prefix("%m [%p] %q%u@%d a=%a h=%h r=%r e=%e b=%b ", &session),
            "2026-01-15 12:34:56.789 UTC [42] alice@mydb a=psql h=127.0.0.1 r=127.0.0.1(54321) e=22012 b=client backend "
        );

        let non_session = sample_ctx(WINTER_MS, "UTC", false);
        assert_eq!(
            format_log_line_prefix("%m [%p] %q%u@%d ", &non_session),
            "2026-01-15 12:34:56.789 UTC [42] "
        );
    }

    #[test]
    fn padding_alignment_and_pathological_width_clamp() {
        let ctx = sample_ctx(WINTER_MS, "UTC", true);
        assert_eq!(format_log_line_prefix("[%10u]", &ctx), "[     alice]");
        assert_eq!(format_log_line_prefix("[%-10u]", &ctx), "[alice     ]");
        assert_eq!(format_log_line_prefix("[%3u]", &ctx), "[alice]");

        let clamped = format_log_line_prefix("%999999u", &ctx);
        assert_eq!(clamped.len(), MAX_PAD_WIDTH);
        assert!(clamped.ends_with("alice"));
        assert!(clamped.starts_with("     "));

        let clamped_left = format_log_line_prefix("%-999999u", &ctx);
        assert_eq!(clamped_left.len(), MAX_PAD_WIDTH);
        assert!(clamped_left.starts_with("alice"));
        assert!(clamped_left.ends_with("     "));
    }

    #[test]
    fn sanitizes_control_ansi_and_bidi_in_dynamic_fields() {
        let ctx = LogPrefixContext {
            unix_ms: WINTER_MS,
            tz: "UTC",
            pid: 7,
            user: "ali\x1b[31mce\r\nforged\u{202E}",
            database: "db\t\x1b]0;title\x07x",
            app_name: "app\u{2028}ok",
            remote_host: "127.0.0.1\r",
            remote_host_port: "h\n:1",
            sqlstate: "22012\x00",
            backend_type: "client\u{2066}",
            is_session: true,
        };
        assert_eq!(format_log_line_prefix("%u|%d|%a|%h|%r|%e|%b", &ctx), "alice forged|db x|appok|127.0.0.1|h :1|22012|client");
    }

    #[test]
    fn unix_epoch_zero_formats_cleanly() {
        let ctx = sample_ctx(0, "UTC", false);
        assert_eq!(format_log_line_prefix("%m %n", &ctx), "1970-01-01 00:00:00.000 UTC 0.000");
    }
}
