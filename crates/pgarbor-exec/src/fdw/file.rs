//! `file_fdw`: a foreign table is the input of COPY FROM. PG `contrib/file_fdw/file_fdw.c`.
use std::sync::Arc;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;
use pgarbor_sql::extra_stmt::{CopyArg, CopyOptionAst};
use pgarbor_sql::ir::CopyOptions;

use super::{invalid_option, split_options, ForeignRows};
use crate::context::ExecContext;
use crate::copy::{CopyChannel, CopyRows, FileChannel};
use crate::runtime::{Executor, Row};

/// `pg_foreign_table` and `pg_attribute`, the contexts that take options.
const TABLE: Oid = 3118;
const COLUMN: Oid = 1249;

const TABLE_OPTIONS: &[&str] = &[
    "filename", "program", "format", "header", "delimiter", "quote", "escape", "null", "default", "encoding",
    "on_error", "log_verbosity", "reject_limit",
];
const COLUMN_OPTIONS: &[&str] = &["force_not_null", "force_null"];

enum Source {
    File(String),
    Program(String),
}

fn option(name: &str, arg: CopyArg) -> CopyOptionAst {
    CopyOptionAst { name: name.to_string(), arg: Some(arg), pos: None }
}

fn boolean(name: &str, value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a Boolean value"))),
    }
}

fn require_role(cx: &ExecContext, role_name: &str, option: &str) -> Result<()> {
    let env = &cx.se.env;
    let snap = env.snapshot();
    let me = env.current_user();
    let graph = RoleGraph::build(snap, env.database())?;
    let held = graph.is_superuser(me)
        || match snap.role_by_name(role_name) {
            Some(role) => graph.has_privs_of_role(me, role.oid)?,
            None => false,
        };
    if held {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied to set the \"{option}\" option of a file_fdw foreign table"),
    )
    .with_detail(format!("Only roles with privileges of the \"{role_name}\" role may set this option.")))
}

/// PG `file_fdw_validator`.
pub(super) fn validate(cx: &mut ExecContext, options: &[String], catalog: Oid) -> Result<()> {
    let valid: &[&str] = match catalog {
        TABLE => TABLE_OPTIONS,
        COLUMN => COLUMN_OPTIONS,
        _ => &[],
    };
    let conflicting = || PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options");
    let mut source = false;
    let mut forced: Vec<&str> = Vec::new();
    let mut copy = Vec::new();
    for (name, value) in split_options(options) {
        if !valid.contains(&name) {
            return Err(invalid_option(name, valid));
        }
        match name {
            "filename" | "program" => {
                if source {
                    return Err(conflicting());
                }
                source = true;
                match name {
                    "filename" => require_role(cx, "pg_read_server_files", name)?,
                    _ => require_role(cx, "pg_execute_server_program", name)?,
                }
            }
            "force_not_null" | "force_null" => {
                if forced.contains(&name) {
                    return Err(conflicting().with_hint(format!("Option \"{name}\" supplied more than once for a column.")));
                }
                forced.push(name);
                boolean(name, value)?;
            }
            _ => copy.push(option(name, CopyArg::Text(value.to_string()))),
        }
    }
    pgarbor_sql::binder::copy::foreign_copy(&copy, &[], "")?;
    if catalog == TABLE && !source {
        return Err(PgError::new(SqlState(*b"HV002"), "either filename or program is required for file_fdw foreign tables"));
    }
    Ok(())
}

pub(super) struct FileRows {
    source: Source,
    options: CopyOptions,
    attnums: Vec<i16>,
    table: Oid,
    width: usize,
    /// The open input and how far it has been read.
    open: Option<(Box<dyn CopyChannel>, CopyRows)>,
}

/// PG `fileGetOptions` and what `fileBeginForeignScan` makes of them.
pub(super) fn scan(cx: &ExecContext, table: Oid) -> Result<FileRows> {
    let snap = cx.se.env.snapshot();
    let rel = snap.relation(table).ok_or_else(|| PgError::internal("a foreign table has vanished"))?;
    let foreign = rel.foreign.as_ref().ok_or_else(|| PgError::internal("a foreign table has no server"))?;
    let mut source = None;
    let mut copy = Vec::new();
    for (name, value) in &foreign.options {
        match name.as_str() {
            "filename" => source = Some(Source::File(value.clone())),
            "program" => source = Some(Source::Program(value.clone())),
            _ => copy.push(option(name, CopyArg::Text(value.clone()))),
        }
    }
    for forced in COLUMN_OPTIONS {
        let mut names = Vec::new();
        for (attnum, options) in &foreign.columns {
            if let Some((_, value)) = options.iter().find(|(n, _)| n == forced) {
                if boolean(forced, value)? {
                    names.extend(rel.columns.iter().find(|c| c.attnum == *attnum).map(|c| c.name.clone()));
                }
            }
        }
        if !names.is_empty() {
            copy.push(option(forced, CopyArg::List(names)));
        }
    }
    let source = source.ok_or_else(|| {
        PgError::new(SqlState(*b"HV002"), "either filename or program is required for file_fdw foreign tables")
    })?;
    let columns: Vec<(i16, &str, bool, bool)> =
        rel.columns.iter().map(|c| (c.attnum, c.name.as_str(), c.dropped, c.generated.is_some())).collect();
    let (options, attnums) = pgarbor_sql::binder::copy::foreign_copy(&copy, &columns, &rel.name)?;
    if options.default_string.is_some() {
        return Err(PgError::unimplemented(super::LEASE, "the default option of file_fdw"));
    }
    let width = columns.len();
    Ok(FileRows { source, options, attnums, table, width, open: None })
}

impl ForeignRows for FileRows {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.open.is_none() {
            let input: Box<dyn CopyChannel> = match &self.source {
                Source::File(path) => Box::new(open(path)?),
                Source::Program(command) => {
                    let session = ex.cx.txn.parallel_reader().map(|t| Arc::clone(t.session()));
                    Box::new(super::program::Program::start(command, session)?)
                }
            };
            let td = std::rc::Rc::new(crate::tabledesc::foreign_table_desc(&ex.cx.se, self.table)?);
            self.open = Some((input, CopyRows::new(td, self.attnums.clone(), self.options.clone())));
        }
        let Some((input, rows)) = self.open.as_mut() else { return Ok(None) };
        let Some(values) = rows.next(ex, input.as_mut())? else { return Ok(None) };
        let mut row: Row = std::iter::repeat_n(Datum::Null, self.width).collect();
        for (attnum, value) in rows.attnums().iter().zip(values) {
            if let Some(slot) = usize::try_from(*attnum - 1).ok().and_then(|i| row.get_mut(i)) {
                *slot = value;
            }
        }
        Ok(Some(row))
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.open = None;
        Ok(())
    }
}

fn open(path: &str) -> Result<FileChannel> {
    if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{path}\" is a directory")));
    }
    FileChannel::open(path)
}
