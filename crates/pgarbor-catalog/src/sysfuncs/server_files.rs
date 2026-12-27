//! Generic file access functions (PostgreSQL `utils/adt/genfile.c`) and `pg_current_logfile`
//! (`utils/adt/misc.c`).
//!
//! A PGArbor database is one file, so its data directory holds that file and, while a server runs, the
//! server's lock file (`postmaster.pid`). No other path is ever looked up on the host:
//!
//! - any other path in the data directory names nothing, which is NULL, no rows, or PostgreSQL's 58P01;
//! - `.` is the data directory itself;
//! - a path out of it fails as in PostgreSQL for a role without the privileges of
//!   `pg_read_server_files`. A role with them could read the host file in PostgreSQL, which PGArbor
//!   does not support: 0A000, because "no such file" could be untrue;
//! - there is no write-ahead log and there are no relation files: the listings of the directories initdb
//!   makes (`pg_wal`, `pg_logical/snapshots`, ...) have no rows.
//!
//! EXECUTE on all of them is revoked from PUBLIC; the caller checks that.
use super::CatalogCallCtx;
use crate::acl::RoleGraph;
use crate::builtin;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::Datum;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

pub const NAMES: &[&str] = pgarbor_types::func::SERVER_FILE_PROCS;

const PG_READ_SERVER_FILES: Oid = 4569;
/// Microseconds from the Unix epoch to PostgreSQL's.
const PG_EPOCH_US: i64 = 946_684_800_000_000;
/// The largest request PostgreSQL can return in one datum: `MaxAllocSize - VARHDRSZ`.
const MAX_READ: i64 = 0x3fff_ffff - 4;

/// Scalar dispatch on `proc.name`. All but `pg_current_logfile` are strict.
pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    match (proc.name, args) {
        ("pg_read_file" | "pg_read_binary_file", [path]) => read(ctx, proc, path, 0, None, false),
        ("pg_read_file" | "pg_read_binary_file", [path, Datum::Bool(missing_ok)]) => {
            read(ctx, proc, path, 0, None, *missing_ok)
        }
        ("pg_read_file" | "pg_read_binary_file", [path, Datum::Int8(offset), Datum::Int8(length)]) => {
            read(ctx, proc, path, *offset, Some(*length), false)
        }
        ("pg_read_file" | "pg_read_binary_file", [path, Datum::Int8(offset), Datum::Int8(length), Datum::Bool(missing_ok)]) => {
            read(ctx, proc, path, *offset, Some(*length), *missing_ok)
        }
        ("pg_stat_file", [path]) => stat(ctx, proc, path, false),
        ("pg_stat_file", [path, Datum::Bool(missing_ok)]) => stat(ctx, proc, path, *missing_ok),
        // No log collector runs, so there is no current log file in any format.
        ("pg_current_logfile", [] | [Datum::Null]) => Ok(Datum::Null),
        ("pg_current_logfile", [Datum::Text(format)]) => match format.as_str() {
            "stderr" | "csvlog" | "jsonlog" => Ok(Datum::Null),
            other => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("log format \"{other}\" is not supported"),
            )
            .with_hint("The supported log formats are \"stderr\", \"csvlog\", and \"jsonlog\".")),
        },
        _ => Err(bad_call(proc)),
    }
}

/// Set-returning dispatch on `proc.name`; all are strict.
pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    match (proc.name, args) {
        ("pg_ls_dir", [path]) => list(ctx, proc, path, false, false),
        ("pg_ls_dir", [path, Datum::Bool(missing_ok), Datum::Bool(dot_dirs)]) => {
            list(ctx, proc, path, *missing_ok, *dot_dirs)
        }
        ("pg_ls_logdir", []) => {
            let directory = ctx.session.setting("log_directory")?.unwrap_or_default();
            match locate_name(&canonicalize(&directory)) {
                Place::DataDirectory => Ok(Vec::new()),
                Place::File(_) | Place::Missing => Err(cannot_open_directory(&directory)),
                Place::Outside => Err(outside()),
            }
        }
        (
            "pg_ls_waldir" | "pg_ls_archive_statusdir" | "pg_ls_summariesdir" | "pg_ls_logicalsnapdir"
            | "pg_ls_logicalmapdir" | "pg_ls_tmpdir",
            [],
        ) => Ok(Vec::new()),
        ("pg_ls_tmpdir", [Datum::Oid(tablespace)]) => {
            if ctx.env.snapshot().tablespace(*tablespace).is_some() {
                Ok(Vec::new())
            } else {
                Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("tablespace with OID {tablespace} does not exist"),
                ))
            }
        }
        // PGArbor has no replication slots.
        ("pg_ls_replslotdir", [Datum::Text(slot)]) => Err(PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("replication slot \"{slot}\" does not exist"),
        )),
        _ => Err(bad_call(proc)),
    }
}

/// `pg_read_file` and `pg_read_binary_file`. `length` is `None` for a read to the end of the file; a
/// negative offset counts from the end.
fn read(
    ctx: &CatalogCallCtx,
    proc: &BuiltinProc,
    path: &Datum,
    offset: i64,
    length: Option<i64>,
    missing_ok: bool,
) -> Result<Datum> {
    let invalid = |message: &str| Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message));
    if length.is_some_and(|l| l < 0) {
        return invalid("requested length cannot be negative");
    }
    let path = checked_path(ctx, proc, path)?;
    if length.is_some_and(|l| l > MAX_READ) {
        return invalid("requested length too large");
    }
    let result = |bytes: Vec<u8>| {
        if proc.name != "pg_read_file" {
            return Ok(Datum::Bytea(bytes));
        }
        String::from_utf8(bytes).map(Datum::text).map_err(|_| {
            PgError::new(SqlState::CHARACTER_NOT_IN_REPERTOIRE, "invalid byte sequence for encoding \"UTF8\"")
        })
    };
    match locate(ctx, &path) {
        // A directory can be opened; only reading from it fails.
        Place::DataDirectory if length == Some(0) => result(Vec::new()),
        Place::DataDirectory => Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("could not read file \"{path}\": Is a directory"),
        )),
        Place::File(file) => match read_part(&file, offset, length) {
            Ok(Some(bytes)) => result(bytes),
            Ok(None) => invalid("requested length too large"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && missing_ok => Ok(Datum::Null),
            Err(e) => Err(file_error(format!("could not open file \"{path}\" for reading"), &e)),
        },
        Place::Missing if missing_ok => Ok(Datum::Null),
        Place::Missing => Err(no_such_file(format!("could not open file \"{path}\" for reading"))),
        Place::Outside => Err(outside()),
    }
}

/// The bytes asked for; `None` if a read to the end would not fit in one datum.
fn read_part(file: &Path, offset: i64, length: Option<i64>) -> std::io::Result<Option<Vec<u8>>> {
    let mut f = std::fs::File::open(file)?;
    if offset < 0 {
        f.seek(SeekFrom::End(offset))?;
    } else {
        f.seek(SeekFrom::Start(offset.unsigned_abs()))?;
    }
    let mut bytes = Vec::new();
    f.take(length.unwrap_or(MAX_READ + 1).unsigned_abs()).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_READ.unsigned_abs()).then_some(bytes))
}

/// `pg_stat_file`: size, access, modification, change, creation (NULL except on Windows), isdir.
fn stat(ctx: &CatalogCallCtx, proc: &BuiltinProc, path: &Datum, missing_ok: bool) -> Result<Datum> {
    let path = checked_path(ctx, proc, path)?;
    match locate(ctx, &path) {
        Place::DataDirectory => {
            let started = Datum::TimestampTz(ctx.session.server_start_time());
            Ok(Datum::record(vec![
                Datum::Int8(0),
                started.clone(),
                started.clone(),
                started,
                Datum::Null,
                Datum::Bool(true),
            ]))
        }
        Place::File(file) => match std::fs::metadata(&file) {
            Ok(m) => {
                let accessed = timestamp(m.accessed());
                let modified = timestamp(m.modified());
                #[cfg(unix)]
                let changed = {
                    use std::os::unix::fs::MetadataExt as _;
                    Datum::TimestampTz(m.ctime().saturating_mul(1_000_000).saturating_sub(PG_EPOCH_US))
                };
                #[cfg(not(unix))]
                let changed = modified.clone();
                Ok(Datum::record(vec![
                    Datum::Int8(i64::try_from(m.len()).unwrap_or(i64::MAX)),
                    accessed,
                    modified,
                    changed,
                    Datum::Null,
                    Datum::Bool(m.is_dir()),
                ]))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && missing_ok => Ok(Datum::Null),
            Err(e) => Err(file_error(format!("could not stat file \"{path}\""), &e)),
        },
        Place::Missing if missing_ok => Ok(Datum::Null),
        Place::Missing => Err(no_such_file(format!("could not stat file \"{path}\""))),
        Place::Outside => Err(outside()),
    }
}

fn timestamp(time: std::io::Result<std::time::SystemTime>) -> Datum {
    time.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .map_or(Datum::Null, |us| Datum::TimestampTz(us - PG_EPOCH_US))
}

/// `pg_ls_dir`.
fn list(ctx: &CatalogCallCtx, proc: &BuiltinProc, path: &Datum, missing_ok: bool, dot_dirs: bool) -> Result<Vec<Datum>> {
    let path = checked_path(ctx, proc, path)?;
    match locate(ctx, &path) {
        Place::DataDirectory => {
            let mut names = Vec::new();
            if dot_dirs {
                names.extend([Datum::text("."), Datum::text("..")]);
            }
            names.extend(
                data_files(ctx)
                    .into_iter()
                    .filter(|(_, file)| file.is_file())
                    .map(|(name, _)| Datum::text(name)),
            );
            Ok(names)
        }
        Place::File(file) if file.is_file() => Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("could not open directory \"{path}\": Not a directory"),
        )),
        Place::File(_) | Place::Missing if missing_ok => Ok(Vec::new()),
        Place::File(_) | Place::Missing => Err(cannot_open_directory(&path)),
        Place::Outside => Err(outside()),
    }
}

/// The files of the data directory that are this database's: the database file under its own name and,
/// while a server runs, its lock file as `postmaster.pid`. Other files beside them are not the server's.
fn data_files(ctx: &CatalogCallCtx) -> Vec<(String, PathBuf)> {
    let Some(db) = ctx.session.database_file() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    if let Some(name) = db.file_name().and_then(|n| n.to_str()) {
        files.push((name.to_string(), db.clone()));
    }
    let mut lock = db.into_os_string();
    lock.push(".postmaster.pid");
    files.push(("postmaster.pid".to_string(), lock.into()));
    files
}

/// What a canonical path names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    DataDirectory,
    /// A file of the data directory.
    File(PathBuf),
    /// In the data directory, where nothing exists.
    Missing,
    /// Somewhere else on the host.
    Outside,
}

fn locate(ctx: &CatalogCallCtx, path: &str) -> Place {
    match locate_name(path) {
        Place::Missing => data_files(ctx)
            .into_iter()
            .find(|(name, _)| name == path)
            .map_or(Place::Missing, |(_, file)| Place::File(file)),
        other => other,
    }
}

fn locate_name(path: &str) -> Place {
    if path == "." {
        Place::DataDirectory
    } else if path.starts_with('/') || has_parent_reference(path) {
        Place::Outside
    } else {
        Place::Missing
    }
}

/// True if a canonical relative path leaves the directory it starts in: only its start can be `..`.
fn has_parent_reference(path: &str) -> bool {
    path == ".." || path.starts_with("../")
}

/// PostgreSQL's `convert_and_check_filename`: the canonical path, refused outside the data and log
/// directories unless the role has the privileges of `pg_read_server_files`.
fn checked_path(ctx: &CatalogCallCtx, proc: &BuiltinProc, path: &Datum) -> Result<String> {
    let Datum::Text(path) = path else {
        return Err(bad_call(proc));
    };
    let path = canonicalize(path);
    let graph = RoleGraph::build(ctx.env.snapshot(), ctx.env.database())?;
    if graph.has_privs_of_role(ctx.env.current_user(), PG_READ_SERVER_FILES)? {
        return Ok(path);
    }
    let refused = |message: &str| Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message));
    if path.starts_with('/') {
        let logs = ctx.session.setting("log_directory")?.unwrap_or_default();
        let in_logs =
            logs.starts_with('/') && path.strip_prefix(&logs).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        if !in_logs {
            return refused("absolute path not allowed");
        }
    } else if has_parent_reference(&path) {
        return refused("path must be in or below the data directory");
    }
    Ok(path)
}

/// PostgreSQL's `canonicalize_path`: no empty or `.` components, no trailing slash, and `..` only at the
/// start of a relative path. The empty path stays empty.
fn canonicalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                // The parent of the root is the root.
                None if absolute => {}
                _ => parts.push(part),
            },
            _ => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() && !path.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn file_error(what: String, e: &std::io::Error) -> PgError {
    match e.kind() {
        std::io::ErrorKind::NotFound => no_such_file(what),
        _ => PgError::new(SqlState::IO_ERROR, format!("{what}: {e}")),
    }
}

fn no_such_file(what: String) -> PgError {
    PgError::new(SqlState::UNDEFINED_FILE, format!("{what}: No such file or directory"))
}

fn cannot_open_directory(path: &str) -> PgError {
    no_such_file(format!("could not open directory \"{path}\""))
}

fn outside() -> PgError {
    PgError::unimplemented("CAT-48", "access to server files outside the data directory")
}

fn bad_call(proc: &BuiltinProc) -> PgError {
    PgError::internal(format!("function {} called with unexpected arguments", proc.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each result is the name PostgreSQL 18.6 prints in `pg_stat_file`'s error.
    #[test]
    fn paths_are_canonicalized_like_postgresql() {
        for (path, canonical) in [
            ("", ""),
            ("./", "."),
            ("a/b/../../c/./d//e/", "c/d/e"),
            ("a/../../b", "../b"),
            ("../../b/..", "../.."),
            ("/../../zz/", "/zz"),
            ("//zz//y", "/zz/y"),
            ("zz/..", "."),
            (".../..x", ".../..x"),
            ("./..//zz", "../zz"),
        ] {
            assert_eq!(canonicalize(path), canonical, "{path}");
        }
    }

    #[test]
    fn only_the_data_directory_exists() {
        assert_eq!(locate_name("."), Place::DataDirectory);
        for path in ["", "x", "..x/y", "PG_VERSION"] {
            assert_eq!(locate_name(path), Place::Missing, "{path}");
        }
        for path in ["/", "/etc/passwd", "..", "../x"] {
            assert_eq!(locate_name(path), Place::Outside, "{path}");
        }
    }
}
