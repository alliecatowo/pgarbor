//! Statement logging for `log_statement`, `log_min_duration_statement`, and `log_duration`
//! (PG `tcop/postgres.c`: `check_log_statement`, `check_log_duration`).
//!
//! All three GUCs default to off/disabled (`none`, `-1`, `off`). When all three are inactive,
//! [`StmtLogConfig::is_active`] returns `false` and callers skip timing and allocation completely.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StmtLogConfig {
    pub(crate) statement: LogStatement,
    pub(crate) min_duration_ms: i64,
    pub(crate) duration: bool,
}

impl StmtLogConfig {
    pub(crate) fn from_guc(g: &GucTable) -> Self {
        let statement = g.show("log_statement").map(|v| LogStatement::parse(&v)).unwrap_or(LogStatement::None);
        let min_duration_ms = guc_derive::int_setting(g, "log_min_duration_statement").unwrap_or(-1);
        let duration = g.show("log_duration").is_ok_and(|v| v == "on");
        Self { statement, min_duration_ms, duration }
    }

    #[inline]
    pub(crate) fn is_active(self) -> bool {
        self.statement != LogStatement::None || self.min_duration_ms >= 0 || self.duration
    }

    #[inline]
    pub(crate) fn needs_timer(self) -> bool {
        self.min_duration_ms >= 0 || self.duration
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
    pub(crate) fn log_before_text(self, db: &Database, sql: &str) -> bool {
        if self.statement == LogStatement::None || sql.is_empty() {
            return false;
        }
        if should_log_text(self.statement, sql) {
            db.server_log(&format!("LOG:  statement: {sql}"));
            true
        } else {
            false
        }
    }

    /// Log duration (and statement text if not already logged) after completion.
    pub(crate) fn log_after(self, db: &Database, elapsed_ms: f64, sql: &str, already_logged: bool) {
        if self.min_duration_ms >= 0 && elapsed_ms >= self.min_duration_ms as f64 {
            if already_logged || sql.is_empty() {
                db.server_log(&format!("LOG:  duration: {elapsed_ms:.3} ms"));
            } else {
                db.server_log(&format!("LOG:  duration: {elapsed_ms:.3} ms  statement: {sql}"));
            }
        } else if self.duration {
            db.server_log(&format!("LOG:  duration: {elapsed_ms:.3} ms"));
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
        let cfg = StmtLogConfig { statement: LogStatement::All, min_duration_ms: 0, duration: false };
        let logged = cfg.log_before_text(&db, "SELECT 99");
        assert!(logged);
        cfg.log_after(&db, 1.25, "SELECT 99", logged);
        let out = logs.lock().expect("lock").clone();
        assert_eq!(out, vec!["LOG:  statement: SELECT 99", "LOG:  duration: 1.250 ms"]);
    }

    #[test]
    fn guc_table_accepts_all_log_statement_and_duration_values() {
        let g = GucTable::new(true);
        assert_eq!(
            StmtLogConfig::from_guc(&g),
            StmtLogConfig { statement: LogStatement::None, min_duration_ms: -1, duration: false }
        );
        g.set("log_statement", &["mod".to_string()], GucScope::Session).expect("set");
        g.set("log_min_duration_statement", &["50ms".to_string()], GucScope::Session).expect("set");
        g.set("log_duration", &["on".to_string()], GucScope::Session).expect("set");
        assert_eq!(
            StmtLogConfig::from_guc(&g),
            StmtLogConfig { statement: LogStatement::Mod, min_duration_ms: 50, duration: true }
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
        assert!(out.iter().any(|l| l == "LOG:  statement: SELECT $1::int"), "got: {out:?}");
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
}
