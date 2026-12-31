//! Server logging and stderr formatting helpers for [`Database`].
use std::sync::Arc;

use super::{Database, DbInner};

pub(super) fn server_setting_inner(inner: &DbInner, name: &str) -> Option<String> {
    if let Some((_, v)) = inner.opts.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
        return Some(v.clone());
    }
    let loaded = inner.server.current();
    loaded.entries.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
}

fn format_stderr_log_line_with(tz: &str, template: &str, message: &str) -> String {
    let unix_ms = pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    let ctx = crate::log_prefix::LogPrefixContext {
        unix_ms,
        tz,
        pid: pgarbor_common::time::process_id(),
        user: "",
        database: "",
        app_name: "",
        remote_host: "",
        remote_host_port: "",
        sqlstate: "",
        backend_type: "",
        is_session: false,
    };
    let prefix = crate::log_prefix::format_log_line_prefix(template, &ctx);
    let trimmed = message.strip_suffix('\n').unwrap_or(message);
    if !trimmed.contains('\n') {
        return format!("{prefix}{message}");
    }
    let mut out = String::with_capacity(prefix.len() + message.len() + 8);
    let mut lines = trimmed.split('\n');
    if let Some(first) = lines.next() {
        out.push_str(&prefix);
        out.push_str(first);
    }
    for line in lines {
        out.push('\n');
        out.push('\t');
        out.push_str(line);
    }
    if message.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn format_stderr_log_line_inner(inner: &DbInner, message: &str) -> String {
    let tz = server_setting_inner(inner, "log_timezone").unwrap_or_else(|| "UTC".to_string());
    let template = server_setting_inner(inner, "log_line_prefix").unwrap_or_else(|| "%m [%p] ".to_string());
    format_stderr_log_line_with(&tz, &template, message)
}

pub(crate) fn emit_server_log(inner: &DbInner, message: &str) {
    let sink = inner.log_sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match sink {
        Some(sink) => sink(message),
        // A closed standard error loses the message, no more.
        None => {
            use std::io::Write as _;
            let line = format_stderr_log_line_inner(inner, message);
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}

impl Database {
    pub(crate) fn log_error_verbosity(&self) -> crate::stmt_log::LogErrorVerbosity {
        self.server_setting("log_error_verbosity")
            .map(|v| crate::stmt_log::LogErrorVerbosity::parse(&v))
            .unwrap_or_default()
    }

    pub(crate) fn log_min_messages(&self) -> crate::stmt_log::LogMessageLevel {
        self.server_setting("log_min_messages")
            .map(|v| crate::stmt_log::LogMessageLevel::parse(&v))
            .unwrap_or_default()
    }

    pub(crate) fn log_timezone_setting(&self) -> String {
        self.server_setting("log_timezone").unwrap_or_else(|| "UTC".to_string())
    }

    pub(crate) fn log_line_prefix_template(&self) -> String {
        self.server_setting("log_line_prefix").unwrap_or_else(|| "%m [%p] ".to_string())
    }

    /// Format a server log message with `log_line_prefix` and `log_timezone` for stderr output.
    /// Continuation lines after `\n` are prefixed with `\t` per PostgreSQL `elog.c`.
    pub fn format_stderr_log_line(&self, message: &str) -> String {
        format_stderr_log_line_with(&self.log_timezone_setting(), &self.log_line_prefix_template(), message)
    }

    pub(crate) fn server_log_at(&self, level: crate::stmt_log::LogMessageLevel, message: &str) {
        if level >= self.log_min_messages() {
            emit_server_log(&self.inner, message);
        }
    }

    pub fn server_log(&self, message: &str) {
        self.server_log_at(crate::stmt_log::LogMessageLevel::from_prefix(message), message);
    }

    /// Server version as an integer (`server_version_num`, `180007` for PostgreSQL 18.7).
    pub fn server_version_num(&self) -> i32 {
        self.server_setting("server_version_num")
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(180007)
    }

    /// Log a standby recovery conflict wait when `log_recovery_conflict_waits` is `on`.
    pub fn log_recovery_conflict_wait(&self, reason: &str, elapsed_ms: f64) {
        let enabled = self
            .server_setting("log_recovery_conflict_waits")
            .and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten())
            .unwrap_or(false);
        if enabled {
            self.server_log(&format!("LOG:  recovery still waiting after {elapsed_ms:.3} ms: {reason}"));
        }
    }

    /// Configured `log_startup_progress_interval` in milliseconds (default `10_000`; `0` disables).
    pub fn startup_progress_interval_ms(&self) -> i64 {
        self.server_setting("log_startup_progress_interval")
            .and_then(|v| {
                let def = crate::guc_def::find_def("log_startup_progress_interval")?;
                crate::guc_value::parse_int(def, &v).ok()
            })
            .unwrap_or(10_000)
    }

    /// Log a startup progress update when `log_startup_progress_interval` is enabled and reached.
    pub fn log_startup_progress(&self, phase: &str, elapsed_ms: f64) {
        let interval = self.startup_progress_interval_ms();
        if interval > 0 && elapsed_ms >= interval as f64 {
            let secs = elapsed_ms / 1000.0;
            self.server_log(&format!("LOG:  {phase}, elapsed time: {secs:.2} s"));
        }
    }

    /// Weak-referenced logger closure for core subsystems (avoids `DbInner` -> `Engine` -> `DbInner` cycles).
    pub(crate) fn lock_wait_logger(&self) -> Arc<dyn Fn(&str) + Send + Sync> {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |message| {
            if let Some(inner) = weak.upgrade() {
                let db = Database::background(inner);
                db.server_log_at(crate::stmt_log::LogMessageLevel::from_prefix(message), message);
            }
        })
    }
}
