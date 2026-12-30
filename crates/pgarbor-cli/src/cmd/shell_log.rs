//! Session log (`psql -L`) and hidden-query echoing (`psql -E` / `ECHO_HIDDEN`) helpers.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::cli::ShellArgs;
use crate::cmd::shell_meta::ShellSettings;
use crate::ctx::{CliError, CliResult, Ctx};

/// Append-opened session log file for `psql -L`.
#[derive(Debug)]
pub struct SessionLog {
    file: File,
}

impl SessionLog {
    /// Open `path` for appending (creating it if needed), returning a psql-style I/O error if unwritable.
    pub fn open(path: &Path) -> CliResult<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| CliError::io(&format!("could not open log file \"{}\"", path.display()), &err))?;
        Ok(Self { file })
    }

    /// Write raw bytes to the log file and flush.
    pub fn write_all(&mut self, bytes: &[u8]) -> CliResult<()> {
        self.file
            .write_all(bytes)
            .and_then(|()| self.file.flush())
            .map_err(|err| CliError::io("could not write log file", &err))
    }

    /// Write PostgreSQL 18.7's query banner to the log file.
    pub fn write_query_banner(&mut self, sql: &str) -> CliResult<()> {
        let banner = format_query_banner(sql);
        self.write_all(banner.as_bytes())
    }
}

/// Exact PostgreSQL 18.7 banner used by `-E` (`ECHO_HIDDEN`) and `-L` (session log file).
pub fn format_query_banner(sql: &str) -> String {
    format!("/******** QUERY *********/\n{sql}\n/************************/\n\n")
}

/// True when hidden internal queries should be echoed (`ECHO_HIDDEN` overrides `-E`).
pub fn echo_hidden_on(settings: &ShellSettings) -> bool {
    if let Some(value) = settings.variables.get("ECHO_HIDDEN") {
        if value.eq_ignore_ascii_case("noexec") {
            return true;
        }
        return crate::pset::parse_bool(value, None).unwrap_or(false);
    }
    settings.echo_hidden
}

/// Initialize session logging (`-L`) and `echo_hidden` (`-E` / `ECHO_HIDDEN`) on `ctx`.
pub fn init_ctx(ctx: &mut Ctx, args: &ShellArgs, settings: &ShellSettings) -> CliResult<()> {
    ctx.echo_hidden = echo_hidden_on(settings);
    ctx.echo_hidden_noexec = settings
        .variables
        .get("ECHO_HIDDEN")
        .is_some_and(|v| v.eq_ignore_ascii_case("noexec"));
    if let Some(path) = &args.log_file {
        ctx.session_log = Some(SessionLog::open(path)?);
    }
    Ok(())
}

/// Print PostgreSQL 18.7's hidden-query banner to stdout (and the session log, if active) when
/// `echo_hidden` is enabled. Returns `true` when `ECHO_HIDDEN=noexec` suppresses execution.
pub fn print_hidden_query(ctx: &mut Ctx, sql: &str) -> bool {
    if ctx.echo_hidden {
        let banner = format_query_banner(sql);
        let _ = ctx.out.write_all(banner.as_bytes());
        let _ = ctx.out.flush();
        if let Some(log) = &mut ctx.session_log {
            let _ = log.write_all(banner.as_bytes());
        }
    }
    ctx.echo_hidden_noexec
}

/// Shared capture buffer used while teeing one query's rendered output to the session log.
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Run `f` while capturing everything written to `ctx.out`, forwarding it to both the real
/// output sink and the active session log (`psql -L`) after writing the query banner.
pub fn with_query_log<T>(ctx: &mut Ctx, sql: &str, f: impl FnOnce(&mut Ctx) -> CliResult<T>) -> CliResult<T> {
    if ctx.session_log.is_none() {
        return f(ctx);
    }
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let saved_out = std::mem::replace(&mut ctx.out, Box::new(CaptureWriter(buffer.clone())));
    let result = f(ctx);
    ctx.out = saved_out;
    let bytes = std::mem::take(&mut *buffer.lock().unwrap_or_else(PoisonError::into_inner));
    if !bytes.is_empty() {
        let out_res = ctx.out.write_all(&bytes).and_then(|()| ctx.out.flush());
        if let Err(err) = out_res {
            return match result {
                Err(orig) => Err(orig),
                Ok(_) => Err(CliError::io("could not write output", &err)),
            };
        }
    }
    if let Some(log) = &mut ctx.session_log {
        let banner_res = log.write_query_banner(sql);
        let body_res = if bytes.is_empty() { Ok(()) } else { log.write_all(&bytes) };
        if let Err(err) = banner_res.and(body_res) {
            return match result {
                Err(orig) => Err(orig),
                Ok(_) => Err(err),
            };
        }
    }
    result
}
