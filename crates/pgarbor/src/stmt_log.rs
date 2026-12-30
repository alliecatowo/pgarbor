//! Statement and server-error logging for `log_statement`, `log_min_duration_statement`,
//! `log_duration`, `log_min_duration_sample`, `log_statement_sample_rate`,
//! `log_transaction_sample_rate`, `log_parameter_max_length`, and `log_error_verbosity`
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StmtLogConfig {
    pub(crate) statement: LogStatement,
    pub(crate) min_duration_ms: i64,
    pub(crate) duration: bool,
    pub(crate) min_duration_sample_ms: i64,
    pub(crate) statement_sample_rate: f64,
    pub(crate) transaction_sample_rate: f64,
    pub(crate) parameter_max_length: i64,
    pub(crate) error_verbosity: LogErrorVerbosity,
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
            error_verbosity: LogErrorVerbosity::Default,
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
        let error_verbosity = g
            .show("log_error_verbosity")
            .map(|v| LogErrorVerbosity::parse(&v))
            .unwrap_or_default();
        Self {
            statement,
            min_duration_ms,
            duration,
            min_duration_sample_ms,
            statement_sample_rate,
            transaction_sample_rate,
            parameter_max_length,
            error_verbosity,
        }
    }

    #[inline]
    pub(crate) fn is_active(self) -> bool {
        self.statement != LogStatement::None
            || self.min_duration_ms >= 0
            || self.duration
            || (self.min_duration_sample_ms >= 0 && self.statement_sample_rate > 0.0)
            || self.transaction_sample_rate > 0.0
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
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::{Database, GucScope, SessionOptions};

    fn captured_db() -> (Database, Arc<Mutex<Vec<String>>>) {
        let db = Database::in_memory().expect("db");
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        db.on_server_log(move |msg| {
            sink.lock().expect("lock").push(msg.to_owned());
        });
        (db, logs)
    }

    #[test]
    fn default_settings_emit_no_logs() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE t(id int); INSERT INTO t VALUES (1); SELECT * FROM t;").expect("ok");
        s.parse("p1", "SELECT $1::int", &[]).expect("parse");
        s.bind("", "p1", &[], &[Some(b"42".to_vec())], &[]).expect("bind");
        let _ = s.execute("", 0).expect("exec");
        let _ = s.sync().expect("sync");
        assert!(logs.lock().expect("lock").is_empty());
    }

    #[test]
    fn log_statement_filters_ddl_mod_all() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");

        s.simple_query("SET log_statement = 'ddl'").expect("set ddl");
        logs.lock().expect("lock").clear();
        s.simple_query("CREATE TABLE t1(id int)").expect("ddl");
        s.simple_query("INSERT INTO t1 VALUES (1)").expect("dml");
        s.simple_query("SELECT * FROM t1").expect("select");
        let ddl_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert_eq!(ddl_logs, vec!["LOG:  statement: CREATE TABLE t1(id int)"]);

        s.simple_query("SET log_statement = 'mod'").expect("set mod");
        logs.lock().expect("lock").clear();
        s.simple_query("INSERT INTO t1 VALUES (2)").expect("insert");
        s.simple_query("SELECT * FROM t1").expect("select");
        let mod_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert_eq!(mod_logs, vec!["LOG:  statement: INSERT INTO t1 VALUES (2)"]);

        s.simple_query("SET log_statement = 'all'").expect("set all");
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 1").expect("select");
        let all_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert_eq!(all_logs, vec!["LOG:  statement: SELECT 1"]);
    }

    #[test]
    fn log_min_duration_statement_and_log_duration_format() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");

        s.simple_query("SET log_min_duration_statement = 0").expect("set");
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 42").expect("select");
        let min_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert_eq!(min_logs.len(), 1);
        assert!(min_logs[0].starts_with("LOG:  duration: "), "got: {}", min_logs[0]);
        assert!(min_logs[0].ends_with(" ms  statement: SELECT 42"), "got: {}", min_logs[0]);

        s.simple_query("SET log_min_duration_statement = -1; SET log_duration = on").expect("set");
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 7").expect("select");
        let dur_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert_eq!(dur_logs.len(), 1);
        assert!(dur_logs[0].starts_with("LOG:  duration: "), "got: {}", dur_logs[0]);
        assert!(!dur_logs[0].contains("statement:"), "got: {}", dur_logs[0]);
    }

    #[test]
    fn log_statement_and_min_duration_do_not_duplicate_text() {
        let (db, logs) = captured_db();
        let cfg = StmtLogConfig {
            statement: LogStatement::All,
            min_duration_ms: 0,
            ..StmtLogConfig::default()
        };
        let logged = cfg.log_before_text(&db, "SELECT 99");
        assert!(logged);
        let rng = Cell::new(1);
        let event = StmtLogEvent {
            elapsed_ms: 1.25,
            sql: "SELECT 99",
            already_logged: logged,
            txn_sampled: false,
            params_detail: None,
        };
        cfg.log_after(&db, event, &rng);
        let out = logs.lock().expect("lock").clone();
        assert_eq!(out, vec!["LOG:  statement: SELECT 99", "LOG:  duration: 1.250 ms"]);
    }

    #[test]
    fn guc_table_accepts_all_log_statement_and_duration_values() {
        let g = GucTable::new(true);
        assert_eq!(StmtLogConfig::from_guc(&g), StmtLogConfig::default());
        assert!(!StmtLogConfig::from_guc(&g).is_active());
        g.set("log_statement", &["mod".to_string()], GucScope::Session).expect("set");
        g.set("log_min_duration_statement", &["50ms".to_string()], GucScope::Session).expect("set");
        g.set("log_duration", &["on".to_string()], GucScope::Session).expect("set");
        g.set("log_min_duration_sample", &["25ms".to_string()], GucScope::Session).expect("set");
        g.set("log_statement_sample_rate", &["0.5".to_string()], GucScope::Session).expect("set");
        g.set("log_transaction_sample_rate", &["0.25".to_string()], GucScope::Session).expect("set");
        g.set("log_parameter_max_length", &["128B".to_string()], GucScope::Session).expect("set");
        g.set("log_error_verbosity", &["verbose".to_string()], GucScope::Session).expect("set");
        assert_eq!(
            StmtLogConfig::from_guc(&g),
            StmtLogConfig {
                statement: LogStatement::Mod,
                min_duration_ms: 50,
                duration: true,
                min_duration_sample_ms: 25,
                statement_sample_rate: 0.5,
                transaction_sample_rate: 0.25,
                parameter_max_length: 128,
                error_verbosity: LogErrorVerbosity::Verbose,
            }
        );
    }

    #[test]
    fn extended_execute_logs_when_enabled() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("SET log_statement = 'all'").expect("set");
        logs.lock().expect("lock").clear();
        s.parse("q1", "SELECT $1::int", &[]).expect("parse");
        s.bind("", "q1", &[], &[Some(b"5".to_vec())], &[]).expect("bind");
        let _ = s.execute("", 0).expect("exec");
        let _ = s.sync().expect("sync");
        let out = logs.lock().expect("lock").clone();
        assert!(
            out.iter().any(|l| l == "LOG:  statement: SELECT $1::int\nDETAIL:  parameters: $1 = '5'"),
            "got: {out:?}"
        );
    }

    #[test]
    fn log_lock_waits_emits_still_waiting_and_acquired() {
        let (db, logs) = captured_db();
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        holder.simple_query("CREATE TABLE lw_t(id int)").expect("create");
        holder.simple_query("BEGIN; LOCK TABLE lw_t IN ACCESS EXCLUSIVE MODE").expect("lock");

        let db2 = db.clone();
        let waiter = std::thread::spawn(move || {
            let mut s = db2.session("main", SessionOptions::default()).expect("waiter");
            s.simple_query("SET log_lock_waits = on; SET deadlock_timeout = '30ms'").expect("set");
            s.simple_query("SELECT * FROM lw_t").expect("select");
        });

        std::thread::sleep(std::time::Duration::from_millis(120));
        holder.simple_query("COMMIT").expect("commit");
        waiter.join().expect("join");

        let out = logs.lock().expect("lock").clone();
        assert!(
            out.iter().any(|l| l.starts_with("LOG:  process ") && l.contains("still waiting for AccessShareLock")),
            "expected still waiting log, got: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.starts_with("LOG:  process ") && l.contains("acquired AccessShareLock")),
            "expected acquired log, got: {out:?}"
        );
    }

    #[test]
    fn log_lock_waits_off_emits_no_lock_logs() {
        let (db, logs) = captured_db();
        let mut holder = db.session("main", SessionOptions::default()).expect("holder");
        holder.simple_query("CREATE TABLE lw_off(id int)").expect("create");
        holder.simple_query("BEGIN; LOCK TABLE lw_off IN ACCESS EXCLUSIVE MODE").expect("lock");

        let db2 = db.clone();
        let waiter = std::thread::spawn(move || {
            let mut s = db2.session("main", SessionOptions::default()).expect("waiter");
            s.simple_query("SET deadlock_timeout = '30ms'").expect("set");
            s.simple_query("SELECT * FROM lw_off").expect("select");
        });

        std::thread::sleep(std::time::Duration::from_millis(100));
        holder.simple_query("COMMIT").expect("commit");
        waiter.join().expect("join");

        let out = logs.lock().expect("lock").clone();
        assert!(out.is_empty(), "expected no logs when log_lock_waits is off, got: {out:?}");
    }

    #[test]
    fn copy_from_scanner_handles_comments_quotes_and_tight_parens() {
        assert!(!is_copy_from("COPY t -- from\n TO '/tmp/out'"));
        assert!(!is_copy_from("COPY t /* from */ TO '/tmp/out'"));
        assert!(!is_copy_from("COPY \"from\" TO '/tmp/out'"));
        assert!(is_copy_from("COPY t(a)FROM '/tmp/in'"));
        assert!(is_copy_from("COPY t(a, /* to */ b) FROM STDIN"));
    }

    #[test]
    fn stmt_log_config_cache_tracks_generation_set_reset_and_rollback() {
        let (db, _logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        assert_eq!(s.stmt_log_cache.get().0, 0);
        let c1 = s.stmt_log_config();
        let g1 = s.stmt_log_cache.get().0;
        assert_eq!(c1.statement, LogStatement::None);
        assert_eq!(g1, s.guc.generation());
        assert_eq!(s.stmt_log_config(), c1);
        assert_eq!(s.stmt_log_cache.get().0, g1);

        s.simple_query("SET log_statement = 'all'").expect("set");
        let c2 = s.stmt_log_config();
        assert_ne!(s.stmt_log_cache.get().0, g1);
        assert_eq!(c2.statement, LogStatement::All);

        s.simple_query("RESET log_statement").expect("reset");
        let c3 = s.stmt_log_config();
        assert_eq!(c3.statement, LogStatement::None);

        s.simple_query("BEGIN; SET LOCAL log_min_duration_sample = 0;").expect("begin");
        assert_eq!(s.stmt_log_config().min_duration_sample_ms, 0);
        s.simple_query("ROLLBACK").expect("rollback");
        assert_eq!(s.stmt_log_config().min_duration_sample_ms, -1);
    }

    #[test]
    fn log_min_duration_sample_respects_statement_sample_rate() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("SET log_statement_sample_rate = 0.0; SET log_min_duration_sample = 0;").expect("set 0");
        assert!(!s.stmt_log_config().is_active());
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 1").expect("select");
        assert!(logs.lock().expect("lock").is_empty());

        s.simple_query("SET log_statement_sample_rate = 1.0;").expect("set 1");
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 2").expect("select");
        let out = logs.lock().expect("lock").clone();
        assert!(out.iter().any(|l| l.contains("duration:") && l.contains("statement: SELECT 2")), "got: {out:?}");

        let rng = Cell::new(42);
        let hits = (0..100).filter(|_| sample_rate(&rng, 0.5)).count();
        assert!(hits > 20 && hits < 80, "expected ~50% sample, got {hits}/100");
    }

    #[test]
    fn log_transaction_sample_rate_logs_and_resets_on_commit_and_rollback() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("SET log_transaction_sample_rate = 1.0;").expect("set");
        logs.lock().expect("lock").clear();

        s.simple_query("BEGIN").expect("begin");
        assert!(s.txn_sampled.get());
        s.simple_query("SELECT 10").expect("s1");
        s.simple_query("SELECT 20").expect("s2");
        s.simple_query("COMMIT").expect("commit");
        assert!(!s.txn_sampled.get());
        let tx_logs = std::mem::take(&mut *logs.lock().expect("lock"));
        assert!(tx_logs.iter().any(|l| l.contains("statement: SELECT 10")), "got: {tx_logs:?}");
        assert!(tx_logs.iter().any(|l| l.contains("statement: SELECT 20")), "got: {tx_logs:?}");

        s.simple_query("BEGIN").expect("begin");
        assert!(s.txn_sampled.get());
        s.simple_query("SELECT 30").expect("s3");
        s.simple_query("ROLLBACK").expect("rollback");
        assert!(!s.txn_sampled.get());
        logs.lock().expect("lock").clear();

        s.simple_query("SET log_transaction_sample_rate = 0.0;").expect("set 0");
        logs.lock().expect("lock").clear();
        s.simple_query("BEGIN; SELECT 40; COMMIT;").expect("tx2");
        assert!(!s.txn_sampled.get());
        assert!(logs.lock().expect("lock").is_empty());

        // No duplication when log_statement = 'all' already logged text.
        s.simple_query("SET log_statement = 'all'; SET log_transaction_sample_rate = 1.0;").expect("set both");
        logs.lock().expect("lock").clear();
        s.simple_query("SELECT 50").expect("s50");
        let both = logs.lock().expect("lock").clone();
        assert_eq!(both.len(), 2, "got: {both:?}");
        assert_eq!(both[0], "LOG:  statement: SELECT 50");
        assert!(both[1].starts_with("LOG:  duration: ") && !both[1].contains("statement:"), "got: {both:?}");
    }

    #[test]
    fn log_parameter_max_length_formats_extended_params() {
        let (db, logs) = captured_db();
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("SET log_statement = 'all';").expect("set");
        let run = |s: &mut crate::Session, logs: &Arc<Mutex<Vec<String>>>| {
            logs.lock().expect("lock").clear();
            s.parse("p", "SELECT $1::text, $2::int", &[]).expect("parse");
            s.bind("", "p", &[], &[Some(b"hello world".to_vec()), None], &[]).expect("bind");
            let _ = s.execute("", 0).expect("exec");
            let _ = s.sync().expect("sync");
            s.close_statement("p").expect("close");
            logs.lock().expect("lock").clone()
        };
        let full = run(&mut s, &logs);
        assert!(full.iter().any(|l| l.contains("DETAIL:  parameters: $1 = 'hello world', $2 = NULL")), "got: {full:?}");
        s.simple_query("SET log_parameter_max_length = 5;").expect("set 5");
        let cut = run(&mut s, &logs);
        assert!(cut.iter().any(|l| l.contains("DETAIL:  parameters: $1 = 'hello...', $2 = NULL")), "got: {cut:?}");
        s.simple_query("SET log_parameter_max_length = 0;").expect("set 0");
        let zero = run(&mut s, &logs);
        assert!(zero.iter().all(|l| !l.contains("DETAIL:  parameters:")), "got: {zero:?}");
        // Control chars / newlines in bound parameters cannot forge log lines.
        logs.lock().expect("lock").clear();
        s.simple_query("SET log_parameter_max_length = -1;").expect("set -1");
        s.parse("p", "SELECT $1::text", &[]).expect("p");
        s.bind("", "p", &[], &[Some(b"ok\nLOG:  forged".to_vec())], &[]).expect("b");
        let (_, _) = (s.execute("", 0).expect("e"), s.sync().expect("sy"));
        s.close_statement("p").expect("c");
        let inj = logs.lock().expect("lock").clone();
        assert!(inj.iter().any(|l| l.contains("ok\\nLOG:  forged")) && inj.iter().all(|l| !l.contains("\nLOG:  forged")), "got: {inj:?}");

        s.simple_query("SET log_statement = 'none'; SET log_min_duration_statement = 0; SET log_parameter_max_length = -1;").expect("set dur");
        let dur = run(&mut s, &logs);
        assert!(dur.iter().any(|l| l.contains("duration:") && l.contains("statement:") && l.contains("DETAIL:  parameters: $1 = 'hello world', $2 = NULL")), "got: {dur:?}");
    }

    #[test]
    fn format_server_error_respects_log_error_verbosity() {
        let err = PgError::new(pgarbor_common::SqlState::DIVISION_BY_ZERO, "division by zero")
            .with_detail("divisor was 0")
            .with_hint("check denominator")
            .with_context_line("autovacuum");
        assert_eq!(format_server_error(&err, LogErrorVerbosity::Terse), "ERROR:  division by zero");
        assert_eq!(
            format_server_error(&err, LogErrorVerbosity::Default),
            "ERROR:  division by zero\nDETAIL:  divisor was 0\nHINT:  check denominator\nCONTEXT:  autovacuum"
        );
        assert_eq!(
            format_server_error(&err, LogErrorVerbosity::Verbose),
            "ERROR:  22012: division by zero\nDETAIL:  divisor was 0\nHINT:  check denominator\nCONTEXT:  autovacuum"
        );
        assert_eq!(LogErrorVerbosity::parse("terse"), LogErrorVerbosity::Terse);
        assert_eq!(LogErrorVerbosity::parse("verbose"), LogErrorVerbosity::Verbose);
        assert_eq!(LogErrorVerbosity::parse("default"), LogErrorVerbosity::Default);
    }
}
