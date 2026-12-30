//! `file_fdw`: a foreign table is the input of COPY FROM. PG `contrib/file_fdw/file_fdw.c`.
use std::sync::Arc;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;
use pgarbor_sql::extra_stmt::{CopyArg, CopyOptionAst};
use pgarbor_sql::ir::{BoundExpr, CopyOptions};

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

/// Whether a `file_fdw` foreign table uses the `program` option (PG `fileAnalyzeForeignTable` skips these).
pub(crate) fn is_program(cx: &ExecContext, oid: Oid) -> bool {
    cx.se
        .env
        .snapshot()
        .relation(oid)
        .and_then(|r| r.foreign.as_ref())
        .is_some_and(|f| f.options.iter().any(|(n, _)| n == "program"))
}

/// Number of 8 KiB pages occupied by a `file_fdw` table's `filename`, or `0` on `program` or metadata error.
pub(crate) fn file_pages(cx: &ExecContext, oid: Oid) -> u32 {
    let snap = cx.se.env.snapshot();
    let Some(path) = snap
        .relation(oid)
        .and_then(|r| r.foreign.as_ref())
        .and_then(|f| f.options.iter().find_map(|(n, v)| (n == "filename").then_some(v.as_str())))
    else {
        return 0;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    u32::try_from(meta.len().saturating_add(8191) / 8192).unwrap_or(u32::MAX)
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
            if let Some((_, value)) = options.iter().find(|(n, _)| n == forced)
                && boolean(forced, value)? {
                    names.extend(rel.columns.iter().find(|c| c.attnum == *attnum).map(|c| c.name.clone()));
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
    let width = columns.len();
    Ok(FileRows { source, options, attnums, table, width, open: None })
}

impl ForeignRows for FileRows {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.open.is_none() {
            let td = std::rc::Rc::new(crate::tabledesc::foreign_table_desc(&ex.cx.se, self.table)?);
            let marker_defaults = if self.options.default_string.is_some() {
                bind_marker_defaults(ex.cx, self.table, &self.attnums)?
            } else {
                Vec::new()
            };
            crate::copy::plan_defaults(ex.cx, marker_defaults.iter().flatten())?;
            let input: Box<dyn CopyChannel> = match &self.source {
                Source::File(path) => Box::new(open(path)?),
                Source::Program(command) => {
                    let session = ex.cx.txn.parallel_reader().map(|t| Arc::clone(t.session()));
                    Box::new(super::program::Program::start(command, session)?)
                }
            };
            self.open = Some((input, CopyRows::new(td, self.attnums.clone(), marker_defaults, self.options.clone())));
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

fn bind_marker_defaults(cx: &ExecContext, table: Oid, attnums: &[i16]) -> Result<Vec<Option<BoundExpr>>> {
    let snap = cx.se.env.snapshot();
    let rel = snap.relation(table).ok_or_else(|| PgError::internal("a foreign table has vanished"))?;
    attnums
        .iter()
        .map(|attnum| {
            let Some(col) = rel.columns.iter().find(|c| c.attnum == *attnum && !c.dropped) else {
                return Ok(None);
            };
            let Some(default) = col.default.as_ref().filter(|_| col.generated.is_none()) else {
                return Ok(None);
            };
            let bound = crate::tabledesc::bind_column_default_text(&cx.se, &default.expr, table, &col.name, col.type_id)?;
            Ok(Some(crate::tabledesc::columns_to_input_refs(bound)?))
        })
        .collect()
}

fn open(path: &str) -> Result<FileChannel> {
    if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{path}\" is a directory")));
    }
    FileChannel::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind, StoredExpr};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::CopyFormat;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;

    fn csv_default_options(marker: &str) -> CopyOptions {
        CopyOptions {
            format: CopyFormat::Csv,
            delimiter: ',',
            null_string: String::new(),
            default_string: Some(marker.to_string()),
            header: false,
            header_match: false,
            quote: '"',
            escape: '"',
            force_quote: Vec::new(),
            force_quote_all: false,
            force_not_null: Vec::new(),
            force_null: Vec::new(),
            freeze: false,
            encoding: None,
            on_error_ignore: false,
            reject_limit: None,
            log_verbosity: pgarbor_sql::ir::CopyLogVerbosity::Default,
            convert_selectively: None,
        }
    }

    #[test]
    fn default_marker_evaluates_defaults_and_rejects_defaultless_marker() -> Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let csv_path = dir.path().join("ok.csv");
        let bad_path = dir.path().join("bad.csv");
        std::fs::write(&csv_path, "\\D,2,\\D\n1,,3\n").expect("write ok.csv");
        std::fs::write(&bad_path, "1,\\D,3\n").expect("write bad.csv");

        let (mut kv, env) = testing::bootstrapped()?;
        let mut table_oid: Oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let mut a = ColumnSpec::new("a", TypeId::INT4);
            a.default = Some(StoredExpr::new("10"));
            let b = ColumnSpec::new("b", TypeId::INT4);
            let mut c = ColumnSpec::new("c", TypeId::TEXT);
            c.default = Some(StoredExpr::new("'hi' || '!'"));
            let spec = CreateTableSpec {
                namespace: PUBLIC_NAMESPACE,
                name: "ft_def".to_string(),
                owner: 10,
                kind: RelKind::ForeignTable,
                persistence: Persistence::Permanent,
                columns: vec![a, b, c],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            table_oid = t
                .create_table(&spec)?
                .ok_or_else(|| PgError::internal("create_table returned no table"))?
                .table;
            Ok(())
        })?;

        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = crate::runtime::Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);

        let mut rows = FileRows {
            source: Source::File(csv_path.display().to_string()),
            options: csv_default_options("\\D"),
            attnums: vec![1, 2, 3],
            table: table_oid,
            width: 3,
            open: None,
        };
        assert_eq!(
            rows.next(&mut ex)?,
            Some(vec![Datum::Int4(10), Datum::Int4(2), Datum::Text("hi!".to_string())])
        );
        assert_eq!(
            rows.next(&mut ex)?,
            Some(vec![Datum::Int4(1), Datum::Null, Datum::Text("3".to_string())])
        );
        assert_eq!(rows.next(&mut ex)?, None);

        // PG 18.7: default marker on a column with no default raises 22P04.
        let mut bad_rows = FileRows {
            source: Source::File(bad_path.display().to_string()),
            options: csv_default_options("\\D"),
            attnums: vec![1, 2, 3],
            table: table_oid,
            width: 3,
            open: None,
        };
        let err = bad_rows.next(&mut ex).expect_err("default marker on defaultless column must fail");
        assert_eq!(err.sqlstate, SqlState(*b"22P04"));
        assert_eq!(err.message, "unexpected default marker in COPY data");
        assert_eq!(err.detail.as_deref(), Some("Column \"b\" has no default value."));

        Ok(())
    }

    #[test]
    fn default_marker_plans_constant_folding_errors_on_empty_file() -> Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty_path = dir.path().join("empty.csv");
        std::fs::write(&empty_path, "").expect("write empty.csv");

        let (mut kv, env) = testing::bootstrapped()?;
        let mut table_oid: Oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let mut a = ColumnSpec::new("a", TypeId::INT4);
            a.default = Some(StoredExpr::new("1 / 0"));
            let spec = CreateTableSpec {
                namespace: PUBLIC_NAMESPACE,
                name: "ft_div0".to_string(),
                owner: 10,
                kind: RelKind::ForeignTable,
                persistence: Persistence::Permanent,
                columns: vec![a],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            table_oid = t
                .create_table(&spec)?
                .ok_or_else(|| PgError::internal("create_table returned no table"))?
                .table;
            Ok(())
        })?;

        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = crate::runtime::Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);

        let mut rows = FileRows {
            source: Source::File(empty_path.display().to_string()),
            options: csv_default_options("\\D"),
            attnums: vec![1],
            table: table_oid,
            width: 1,
            open: None,
        };
        let err = rows.next(&mut ex).expect_err("DEFAULT (1/0) must fail on empty CSV");
        assert_eq!(err.sqlstate, SqlState::DIVISION_BY_ZERO);
        Ok(())
    }
}
