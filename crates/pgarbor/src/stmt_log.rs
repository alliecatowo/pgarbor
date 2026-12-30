//! Statement and server-error logging for `log_statement`, `log_min_duration_statement`,
//! `log_duration`, `log_min_duration_sample`, `log_statement_sample_rate`,
//! `log_transaction_sample_rate`, `log_parameter_max_length`, `log_error_verbosity`,
//! and `log_min_messages`
//! (PG `tcop/postgres.c`: `check_log_statement`, `check_log_duration`, `utils/error/elog.c`).
//!
//! All statement-logging GUCs default to off/disabled (`none`, `-1`, `off`, `-1`, `1.0`, `0.0`).
//! When all are inactive, [`StmtLogConfig::is_active`] returns `false` and callers skip timing
//! and allocation completely.
use std::cell::Cell;

use pgarbor_common::PgError;
use pgarbor_sql::classify::{classify_parsed, StmtClass, StmtFamily};
use pgarbor_sql::RawStatement;

use crate::database::Database;
use crate::guc::GucTable;
use crate::guc_derive;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogStatement {
    None,
    Ddl,
    Mod,
    All,
}

impl LogStatement {
    fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "ddl" => Self::Ddl,
            "mod" => Self::Mod,
            "all" => Self::All,
            _ => Self::None,
        }
    }
}

/// Verbosity for server-logged errors (`log_error_verbosity`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LogErrorVerbosity {
    Terse,
    #[default]
    Default,
    Verbose,
}

impl LogErrorVerbosity {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "terse" => Self::Terse,
            "verbose" => Self::Verbose,
            _ => Self::Default,
        }
    }
}

/// Server message severity levels for `log_min_messages` (PG `guc_tables.c` priority order:
/// `DEBUG5 < ... < WARNING < ERROR < LOG < FATAL < PANIC`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LogMessageLevel {
    Debug5,
    Debug4,
    Debug3,
    Debug2,
    Debug1,
    Info,
    Notice,
    #[default]
    Warning,
    Error,
    Log,
    Fatal,
    Panic,
}

impl LogMessageLevel {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "debug5" => Self::Debug5,
            "debug4" => Self::Debug4,
            "debug3" => Self::Debug3,
            "debug2" | "debug" => Self::Debug2,
            "debug1" => Self::Debug1,
            "info" => Self::Info,
            "notice" => Self::Notice,
            "warning" => Self::Warning,
            "error" => Self::Error,
            "log" => Self::Log,
            "fatal" => Self::Fatal,
            "panic" => Self::Panic,
            _ => Self::Warning,
        }
    }

    pub(crate) fn from_prefix(message: &str) -> Self {
        let Some((prefix, _)) = message.trim_start().split_once(':') else {
            return Self::Log;
        };
        match prefix.trim_end().to_ascii_uppercase().as_str() {
            "DEBUG5" => Self::Debug5,
            "DEBUG4" => Self::Debug4,
            "DEBUG3" => Self::Debug3,
            "DEBUG2" | "DEBUG" => Self::Debug2,
            "DEBUG1" => Self::Debug1,
            "INFO" => Self::Info,
            "NOTICE" => Self::Notice,
            "WARNING" => Self::Warning,
            "ERROR" => Self::Error,
            "LOG" => Self::Log,
            "FATAL" => Self::Fatal,
            "PANIC" => Self::Panic,
            _ => Self::Log,
        }
    }

    pub(crate) fn from_severity(severity: pgarbor_common::Severity) -> Self {
        match severity {
            pgarbor_common::Severity::Debug => Self::Debug1,
            pgarbor_common::Severity::Info => Self::Info,
            pgarbor_common::Severity::Notice => Self::Notice,
            pgarbor_common::Severity::Warning => Self::Warning,
            pgarbor_common::Severity::Error => Self::Error,
            pgarbor_common::Severity::Log => Self::Log,
            pgarbor_common::Severity::Fatal => Self::Fatal,
            pgarbor_common::Severity::Panic => Self::Panic,
        }
    }
}

/// Format a [`PgError`] for the server log according to `log_error_verbosity`.
/// - `default`: `"{severity}:  {message}"` plus any `DETAIL:`, `HINT:`, and `CONTEXT:` lines.
/// - `terse`: `"{severity}:  {message}"` only (strips `DETAIL:`, `HINT:`, and `CONTEXT:`).
/// - `verbose`: `"{severity}:  {sqlstate}: {message}"` plus `DETAIL:`, `HINT:`, and `CONTEXT:`.
pub(crate) fn format_server_error(error: &PgError, verbosity: LogErrorVerbosity) -> String {
    let sev = error.severity.as_str();
    let mut out = match verbosity {
        LogErrorVerbosity::Verbose => format!("{sev}:  {}: {}", error.sqlstate.code(), error.message),
        LogErrorVerbosity::Terse | LogErrorVerbosity::Default => format!("{sev}:  {}", error.message),
    };
    if verbosity != LogErrorVerbosity::Terse {
        if let Some(detail) = &error.detail {
            out.push_str("\nDETAIL:  ");
            out.push_str(detail);
        }
        if let Some(hint) = &error.hint {
            out.push_str("\nHINT:  ");
            out.push_str(hint);
        }
        if let Some(context) = &error.context {
            out.push_str("\nCONTEXT:  ");
            out.push_str(context);
        }
    }
    out
}

/// Fast SplitMix64 step in `[0.0, 1.0)` for log sampling without disturbing SQL `random()`.
pub(crate) fn sample_rate(state: &Cell<u64>, rate: f64) -> bool {
    if !rate.is_finite() || rate <= 0.0 {
        return false;
    }
    if rate >= 1.0 {
        return true;
    }
    let next = state.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
    state.set(next);
    let mut z = next;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let unit = (z >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
    unit < rate
}

/// Event metadata passed to [`StmtLogConfig::log_after`].
pub(crate) struct StmtLogEvent<'a> {
    pub(crate) elapsed_ms: f64,
    pub(crate) sql: &'a str,
    pub(crate) already_logged: bool,
    pub(crate) txn_sampled: bool,
    pub(crate) params_detail: Option<&'a str>,
}

/// Truncate `s` to at most `max_bytes` bytes without splitting a UTF-8 code point.
pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StmtLogConfig {
    pub(crate) statement: LogStatement,
    pub(crate) min_duration_ms: i64,
    pub(crate) duration: bool,
    pub(crate) min_duration_sample_ms: i64,
    pub(crate) statement_sample_rate: f64,
    pub(crate) transaction_sample_rate: f64,
    pub(crate) parameter_max_length: i64,
    pub(crate) parameter_max_length_on_error: i64,
    pub(crate) error_verbosity: LogErrorVerbosity,
    pub(crate) debug_print_parse: bool,
    pub(crate) debug_print_rewritten: bool,
    pub(crate) debug_print_plan: bool,
    pub(crate) debug_pretty_print: bool,
    pub(crate) log_parser_stats: bool,
    pub(crate) log_planner_stats: bool,
    pub(crate) log_executor_stats: bool,
    pub(crate) log_statement_stats: bool,
    pub(crate) log_min_messages: LogMessageLevel,
    pub(crate) log_min_error_statement: LogMessageLevel,
    pub(crate) track_activity_query_size: usize,
    pub(crate) track_cost_delay_timing: bool,
    pub(crate) track_wal_io_timing: bool,
    pub(crate) log_recovery_conflict_waits: bool,
}

impl Default for StmtLogConfig {
    fn default() -> Self {
        Self {
            statement: LogStatement::None,
            min_duration_ms: -1,
            duration: false,
            min_duration_sample_ms: -1,
            statement_sample_rate: 1.0,
            transaction_sample_rate: 0.0,
            parameter_max_length: -1,
            parameter_max_length_on_error: 0,
            error_verbosity: LogErrorVerbosity::Default,
            debug_print_parse: false,
            debug_print_rewritten: false,
            debug_print_plan: false,
            debug_pretty_print: true,
            log_parser_stats: false,
            log_planner_stats: false,
            log_executor_stats: false,
            log_statement_stats: false,
            log_min_messages: LogMessageLevel::Warning,
            log_min_error_statement: LogMessageLevel::Error,
            track_activity_query_size: 1024,
            track_cost_delay_timing: false,
            track_wal_io_timing: false,
            log_recovery_conflict_waits: false,
        }
    }
}

fn parse_rate(g: &GucTable, name: &str, default: f64) -> f64 {
    g.show(name)
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0))
        .unwrap_or(default)
}

impl StmtLogConfig {
    pub(crate) fn from_guc(g: &GucTable) -> Self {
        let statement = g.show("log_statement").map(|v| LogStatement::parse(&v)).unwrap_or(LogStatement::None);
        let min_duration_ms = guc_derive::int_setting(g, "log_min_duration_statement").unwrap_or(-1);
        let duration = g.show("log_duration").is_ok_and(|v| v == "on");
        let min_duration_sample_ms = guc_derive::int_setting(g, "log_min_duration_sample").unwrap_or(-1);
        let statement_sample_rate = parse_rate(g, "log_statement_sample_rate", 1.0);
        let transaction_sample_rate = parse_rate(g, "log_transaction_sample_rate", 0.0);
        let parameter_max_length = guc_derive::int_setting(g, "log_parameter_max_length").unwrap_or(-1);
        let parameter_max_length_on_error = guc_derive::int_setting(g, "log_parameter_max_length_on_error").unwrap_or(0);
        let error_verbosity = g
            .show("log_error_verbosity")
            .map(|v| LogErrorVerbosity::parse(&v))
            .unwrap_or_default();
        let debug_print_parse = g.show("debug_print_parse").is_ok_and(|v| v == "on");
        let debug_print_rewritten = g.show("debug_print_rewritten").is_ok_and(|v| v == "on");
        let debug_print_plan = g.show("debug_print_plan").is_ok_and(|v| v == "on");
        let debug_pretty_print = g.show("debug_pretty_print").map_or(true, |v| v == "on");
        let log_parser_stats = g.show("log_parser_stats").is_ok_and(|v| v == "on");
        let log_planner_stats = g.show("log_planner_stats").is_ok_and(|v| v == "on");
        let log_executor_stats = g.show("log_executor_stats").is_ok_and(|v| v == "on");
        let log_statement_stats = g.show("log_statement_stats").is_ok_and(|v| v == "on");
        let log_min_messages = g
            .show("log_min_messages")
            .map(|v| LogMessageLevel::parse(&v))
            .unwrap_or_default();
        let log_min_error_statement = g
            .show("log_min_error_statement")
            .map(|v| LogMessageLevel::parse(&v))
            .unwrap_or(LogMessageLevel::Error);
        let track_activity_query_size = guc_derive::int_setting(g, "track_activity_query_size")
            .unwrap_or(1024)
            .clamp(100, 1_048_576) as usize;
        let track_cost_delay_timing = g.show("track_cost_delay_timing").is_ok_and(|v| v == "on");
        let track_wal_io_timing = g.show("track_wal_io_timing").is_ok_and(|v| v == "on");
        let log_recovery_conflict_waits = g.show("log_recovery_conflict_waits").is_ok_and(|v| v == "on");
        Self {
            statement,
            min_duration_ms,
            duration,
            min_duration_sample_ms,
            statement_sample_rate,
            transaction_sample_rate,
            parameter_max_length,
            parameter_max_length_on_error,
            error_verbosity,
            debug_print_parse,
            debug_print_rewritten,
            debug_print_plan,
            debug_pretty_print,
            log_parser_stats,
            log_planner_stats,
            log_executor_stats,
            log_statement_stats,
            log_min_messages,
            log_min_error_statement,
            track_activity_query_size,
            track_cost_delay_timing,
            track_wal_io_timing,
            log_recovery_conflict_waits,
        }
    }

    #[inline]
    pub(crate) fn any_debug_or_stats(self) -> bool {
        self.debug_print_parse
            || self.debug_print_rewritten
            || self.debug_print_plan
            || self.log_parser_stats
            || self.log_planner_stats
            || self.log_executor_stats
            || self.log_statement_stats
    }

    #[inline]
    pub(crate) fn is_active(self) -> bool {
        self.statement != LogStatement::None
            || self.min_duration_ms >= 0
            || self.duration
            || (self.min_duration_sample_ms >= 0 && self.statement_sample_rate > 0.0)
            || self.transaction_sample_rate > 0.0
            || self.any_debug_or_stats()
    }

    /// Emit a PG-style debug tree (`LOG:  {label}:\nDETAIL:  ...`) to the server log.
    pub(crate) fn log_debug_tree(self, db: &Database, label: &str, tree: &impl std::fmt::Debug) {
        if self.log_min_messages > LogMessageLevel::Log {
            return;
        }
        let raw = if self.debug_pretty_print {
            format!("{tree:#?}")
        } else {
            format!("{tree:?}")
        };
        let formatted = sanitize_debug_tree(raw, self.debug_pretty_print);
        db.server_log(&format!("LOG:  {label}:\nDETAIL:  {formatted}"));
    }

    /// Emit a PG-style phase timing block to the server log.
    pub(crate) fn log_phase_stats(self, db: &Database, title: &str, elapsed_ms: f64) {
        if self.log_min_messages > LogMessageLevel::Log {
            return;
        }
        let secs = elapsed_ms / 1000.0;
        db.server_log(&format!(
            "LOG:  {title}\nDETAIL:  ! system usage stats:\n!       {secs:.6} s elapsed"
        ));
    }

    #[inline]
    pub(crate) fn needs_timer(self) -> bool {
        self.min_duration_ms >= 0
            || self.duration
            || (self.min_duration_sample_ms >= 0 && self.statement_sample_rate > 0.0)
            || self.transaction_sample_rate > 0.0
    }

    #[inline]
    pub(crate) fn might_log_statement(self, txn_sampled: bool) -> bool {
        txn_sampled
            || self.statement != LogStatement::None
            || self.min_duration_ms >= 0
            || (self.min_duration_sample_ms >= 0 && self.statement_sample_rate > 0.0)
    }

    /// Log the statement text before execution if `log_statement` matches `raw`.
    /// Returns `true` if a `LOG:  statement: ...` line was emitted.
    pub(crate) fn log_before(self, db: &Database, raw: &RawStatement, sql: &str) -> bool {
        if self.statement == LogStatement::None || sql.is_empty() {
            return false;
        }
        if should_log_raw(self.statement, raw, sql) {
            db.server_log(&format!("LOG:  statement: {sql}"));
            true
        } else {
            false
        }
    }

    /// Log the statement text before execution when only SQL text is available (cursors / extended Execute).
    /// Returns `true` if a `LOG:  statement: ...` line was emitted.
    #[cfg(test)]
    pub(crate) fn log_before_text(self, db: &Database, sql: &str) -> bool {
        self.log_before_text_with_params(db, sql, None)
    }

    /// Like [`Self::log_before_text`], appending `DETAIL:  parameters: ...` when `params_detail` is `Some`.
    pub(crate) fn log_before_text_with_params(
        self,
        db: &Database,
        sql: &str,
        params_detail: Option<&str>,
    ) -> bool {
        if self.statement == LogStatement::None || sql.is_empty() {
            return false;
        }
        if should_log_text(self.statement, sql) {
            match params_detail {
                Some(p) => db.server_log(&format!("LOG:  statement: {sql}\nDETAIL:  parameters: {p}")),
                None => db.server_log(&format!("LOG:  statement: {sql}")),
            }
            true
        } else {
            false
        }
    }

    /// Log duration (and statement text + parameters if not already logged) after completion.
    pub(crate) fn log_after(self, db: &Database, event: StmtLogEvent<'_>, rng: &Cell<u64>) {
        let over_min = self.min_duration_ms >= 0 && event.elapsed_ms >= self.min_duration_ms as f64;
        let over_sample = !over_min
            && !event.txn_sampled
            && self.min_duration_sample_ms >= 0
            && event.elapsed_ms >= self.min_duration_sample_ms as f64
            && sample_rate(rng, self.statement_sample_rate);
        if over_min || event.txn_sampled || over_sample {
            if event.already_logged || event.sql.is_empty() {
                db.server_log(&format!("LOG:  duration: {:.3} ms", event.elapsed_ms));
            } else {
                match event.params_detail {
                    Some(p) => db.server_log(&format!(
                        "LOG:  duration: {:.3} ms  statement: {}\nDETAIL:  parameters: {p}",
                        event.elapsed_ms, event.sql
                    )),
                    None => db.server_log(&format!(
                        "LOG:  duration: {:.3} ms  statement: {}",
                        event.elapsed_ms, event.sql
                    )),
                }
            }
        } else if self.duration {
            db.server_log(&format!("LOG:  duration: {:.3} ms", event.elapsed_ms));
        }
    }

    /// Format a server-logged error according to `log_min_messages`, `log_error_verbosity`,
    /// and `log_min_error_statement`. Returns `None` if below `log_min_messages`.
    pub(crate) fn format_error_statement(
        self,
        err: &PgError,
        sql: &str,
        params_detail: Option<&str>,
    ) -> Option<(LogMessageLevel, String)> {
        let lvl = LogMessageLevel::from_severity(err.severity);
        if lvl < self.log_min_messages {
            return None;
        }
        let mut out = format_server_error(err, self.error_verbosity);
        if lvl >= self.log_min_error_statement && !sql.is_empty() {
            out.push_str("\nSTATEMENT:  ");
            out.push_str(sql);
            if let Some(p) = params_detail {
                out.push_str("\nDETAIL:  parameters: ");
                out.push_str(p);
            }
        }
        Some((lvl, out))
    }
}

fn is_bidi_or_line_sep(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

pub(crate) fn sanitize_debug_tree(raw: String, pretty: bool) -> String {
    let needs_clean = raw.chars().any(|c| {
        is_bidi_or_line_sep(c)
            || (c.is_control() && (!pretty || (c != '\n' && c != '\t')))
    });
    if !needs_clean {
        return raw;
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // ANSI CSI: ESC [ ... <final byte 0x40..=0x7E>
                Some('[') => {
                    let _ = chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // ANSI OSC: ESC ] ... (BEL or ESC \)
                Some(']') => {
                    let _ = chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if is_bidi_or_line_sep(c) {
            continue;
        }
        if c.is_control() {
            if pretty && (c == '\n' || c == '\t') {
                out.push(c);
            } else if !pretty && matches!(c, '\n' | '\t') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn should_log_raw(level: LogStatement, raw: &RawStatement, sql: &str) -> bool {
    match level {
        LogStatement::None => false,
        LogStatement::All => true,
        LogStatement::Ddl | LogStatement::Mod => match classify_parsed(&raw.parsed) {
            StmtClass::Handled(family) => family_matches(level, family, sql),
            _ => false,
        },
    }
}

fn family_matches(level: LogStatement, family: StmtFamily, sql: &str) -> bool {
    let is_ddl = matches!(
        family,
        StmtFamily::CreateTable
            | StmtFamily::CreateIndex
            | StmtFamily::CreateView
            | StmtFamily::CreateSchema
            | StmtFamily::CreateDatabase
            | StmtFamily::CreateSequence
            | StmtFamily::CreateDomain
            | StmtFamily::CreateType
            | StmtFamily::CreateFunction
            | StmtFamily::CreateRole
            | StmtFamily::AlterTable
            | StmtFamily::AlterOther
            | StmtFamily::Drop
            | StmtFamily::Comment
            | StmtFamily::Grant
            | StmtFamily::Truncate
            | StmtFamily::Policy
    );
    if is_ddl {
        return true;
    }
    if family == StmtFamily::Extra {
        return should_log_text(level, sql);
    }
    if level == LogStatement::Mod {
        return matches!(
            family,
            StmtFamily::Insert | StmtFamily::Update | StmtFamily::Delete | StmtFamily::Merge
        ) || (family == StmtFamily::Copy && is_copy_from(sql));
    }
    false
}

/// Skip leading whitespace and SQL comments to inspect the leading keywords of `sql`.
fn leading_keywords(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut words = Vec::with_capacity(4);
    while i < bytes.len() && words.len() < 4 {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == start {
            break;
        }
        words.push(sql[start..i].to_ascii_lowercase());
    }
    words
}

fn is_copy_from(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut comment_depth = 1usize;
            while i + 1 < bytes.len() && comment_depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth > 0 {
                break;
            }
        } else if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    i += 1;
                    if bytes.get(i) == Some(&quote) {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth = depth.saturating_sub(1);
            i += 1;
        } else if b == b';' {
            break;
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if depth == 0 {
                let word = &sql[start..i];
                if word.eq_ignore_ascii_case("from") {
                    return true;
                }
                if word.eq_ignore_ascii_case("to") {
                    return false;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

fn should_log_text(level: LogStatement, sql: &str) -> bool {
    match level {
        LogStatement::None => false,
        LogStatement::All => true,
        LogStatement::Ddl | LogStatement::Mod => {
            let kw = leading_keywords(sql);
            let first = kw.first().map(String::as_str).unwrap_or("");
            let ddl = matches!(
                first,
                "create" | "alter" | "drop" | "truncate" | "grant" | "revoke" | "comment" | "reindex" | "security"
            );
            if ddl {
                return true;
            }
            if level == LogStatement::Mod {
                return matches!(first, "insert" | "update" | "delete" | "merge")
                    || (first == "copy" && is_copy_from(sql));
            }
            false
        }
    }
}

#[cfg(test)]
#[path = "stmt_log_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "stmt_log_guc_tests.rs"]
mod guc_tests;
