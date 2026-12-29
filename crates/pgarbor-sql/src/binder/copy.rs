//! COPY (SQL-42). PG references: `copy.c` (`DoCopy`, `ProcessCopyOptions`, `CopyGetAttnums`), `copyfrom.c`
//! (`BeginCopyFrom`) and `copyto.c` (`BeginCopyTo`).
//!
//! `bind_copy(b, stmt)` turns the parsed [`CopyStmt`] (`parser_copy`) into `BoundStatement::Copy`:
//! * A table source binds through `target_table` (COPY FROM needs the defaults and checks of an INSERT). The
//!   column list keeps its order; without one, all live non-generated columns are copied.
//! * `COPY (query) TO` binds the query, or an INSERT/UPDATE/DELETE/MERGE with RETURNING, as its own statement.
//! * STDIN and STDOUT are interchangeable in the grammar: the direction selects the pipe.
//! * Options are resolved in statement order (each option's own error carries its position), then checked
//!   against each other in the order of `ProcessCopyOptions` (those errors carry none).
//! * `WHERE` is a boolean over the target columns; no sub-queries, aggregates, window functions,
//!   set-returning functions or generated columns.
//! * Errors about the relation or the column lists carry no position, as in PostgreSQL.
use pgarbor_catalog::acl::{effective_acl, has_privilege, AclObject, RoleGraph};
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{CatalogEnv, RelKind, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::text::encoding::{encoding_id, name_of};
use sqlparser::ast::{Expr, Ident, ObjectName, Statement};

use super::context::{Binder, ExprCtx};
use super::select::{self, QueryCtx};
use super::target_table::{self, DmlKind};
use crate::diag::{self, ExprClause};
use crate::extra_stmt::{CopyArg, CopyOptionAst, CopySourceAst, CopyStmt, CopyTargetAst};
use crate::ir::stmt::{CopyLogVerbosity, Overriding, RulePrivilege};
use crate::ir::{
    BoundCopy, BoundExpr, BoundQuery, BoundStatement, CopyDirection, CopyEndpoint, CopyFormat, CopyOptions, CopyTarget,
    TargetTable,
};
use crate::names::qual_name;

/// A FORCE_* option: `*` or a list of column names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ColumnSet {
    All,
    Names(Vec<String>),
}

/// `CopyHeaderChoice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Header {
    No,
    Yes,
    Match,
}

/// `CopyFormatOptions` after `ProcessCopyOptions` (column lists still by name).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedOptions {
    format: CopyFormat,
    delimiter: char,
    null_string: String,
    default_string: Option<String>,
    header: Header,
    quote: char,
    escape: char,
    encoding: Option<String>,
    freeze: bool,
    force_quote: Option<ColumnSet>,
    force_not_null: Option<ColumnSet>,
    force_null: Option<ColumnSet>,
    convert_selectively: Option<ColumnSet>,
    on_error_ignore: bool,
    log_verbosity: CopyLogVerbosity,
    reject_limit: Option<i64>,
}

/// A column as `CopyGetAttnums` sees it.
struct ColSpec<'s> {
    attnum: i16,
    name: &'s str,
    dropped: bool,
    generated: bool,
}

/// What a COPY table name resolves to.
enum CopyRelation<'a> {
    Relation(&'a Relation),
    Sequence(String),
}

/// Bind COPY.
pub fn bind_copy(b: &mut Binder, stmt: &CopyStmt) -> Result<BoundStatement> {
    let mut requires = Vec::new();
    let (target, resolved, forces, where_) = match &stmt.source {
        CopySourceAst::Table { name, columns } => {
            b.scopes.push(super::scope::QueryScope::new(super::scope::ScopeKind::TableExpr));
            let result = bind_table_copy(b, stmt, name, columns);
            b.scopes.pop();
            result?
        }
        CopySourceAst::Query { statement, overriding, cte_overriding } => {
            b.cte_overriding = cte_overriding.clone();
            // `DoCopy` reads the options only after the relation checks; a query has none, and
            // `BeginCopyTo` reads them before it analyzes the query.
            let resolved = resolve_options(&stmt.options, false)?;
            let (bound, rule_requires) = bind_copy_query(b, statement, *overriding)?;
            requires = rule_requires;
            let output = bound
                .result_columns()
                .ok_or_else(|| not_supported("COPY query must have a RETURNING clause"))?;
            let specs: Vec<ColSpec<'_>> = output
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let attnum = i16::try_from(i + 1).map_err(|_| PgError::internal("COPY query has too many columns"))?;
                    Ok(ColSpec { attnum, name: c.name.as_str(), dropped: false, generated: false })
                })
                .collect::<Result<_>>()?;
            let all: Vec<i16> = specs.iter().map(|c| c.attnum).collect();
            let forces = resolve_forces(&specs, None, &all, &resolved)?;
            (CopyTarget::Query(Box::new(bound)), resolved, forces, None)
        }
    };

    let options = copy_options(resolved, forces);
    Ok(BoundStatement::Copy(Box::new(BoundCopy {
        direction: if stmt.is_from { CopyDirection::From } else { CopyDirection::To },
        target,
        endpoint: copy_endpoint(&stmt.target, stmt.is_from),
        options,
        where_,
        requires,
    })))
}

fn copy_options(resolved: ResolvedOptions, forces: ForceColumns) -> CopyOptions {
    CopyOptions {
        format: resolved.format,
        delimiter: resolved.delimiter,
        null_string: resolved.null_string,
        header: resolved.header != Header::No,
        header_match: resolved.header == Header::Match,
        quote: resolved.quote,
        escape: resolved.escape,
        force_quote_all: resolved.force_quote == Some(ColumnSet::All),
        force_quote: forces.quote,
        force_not_null: forces.not_null,
        force_null: forces.null,
        convert_selectively: forces.convert,
        encoding: resolved.encoding,
        freeze: resolved.freeze,
        default_string: resolved.default_string,
        on_error_ignore: resolved.on_error_ignore,
        log_verbosity: resolved.log_verbosity,
        reject_limit: resolved.reject_limit,
    }
}

/// `ProcessCopyOptions` and `BeginCopyFrom` for options that a foreign-data wrapper keeps. `columns` are
/// `(attnum, name, dropped, generated)`; the second result is the columns the input holds.
pub fn foreign_copy(
    options: &[CopyOptionAst],
    columns: &[(i16, &str, bool, bool)],
    relation: &str,
) -> Result<(CopyOptions, Vec<i16>)> {
    let resolved = resolve_options(options, true)?;
    let specs: Vec<ColSpec<'_>> =
        columns.iter().map(|&(attnum, name, dropped, generated)| ColSpec { attnum, name, dropped, generated }).collect();
    let attnums = copy_attnums(&specs, Some(relation), None)?;
    let forces = resolve_forces(&specs, Some(relation), &attnums, &resolved)?;
    Ok((copy_options(resolved, forces), attnums))
}

type BoundSource = (CopyTarget, ResolvedOptions, ForceColumns, Option<BoundExpr>);

/// 42501 unless the current user holds INSERT (`COPY FROM`) or SELECT on the table, or on every column copied.
fn require_copy_privilege(b: &mut Binder, rel: &Relation, columns: &[Ident], is_from: bool) -> Result<()> {
    let env = b.env;
    let user = env.current_user();
    let mode = if is_from { acl_mode::INSERT } else { acl_mode::SELECT };
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let acl = effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
    if graph.predefined_data_privileges(user) & mode != 0 || has_privilege(&graph, user, rel.owner, &acl, mode)? {
        return Ok(());
    }
    let names: Vec<String> = columns.iter().map(|id| b.ident(id)).collect();
    // Without a column list, COPY leaves the generated columns out (PG `CopyGetAttnums`).
    let listed = |name: &String, generated: bool| if names.is_empty() { !generated } else { names.contains(name) };
    let mut copied = rel.columns.iter().filter(|c| !c.dropped && listed(&c.name, c.generated.is_some())).peekable();
    let mut held = copied.peek().is_some();
    for column in copied {
        held = held
            && match &column.acl {
                Some(acl) => has_privilege(&graph, user, rel.owner, acl, mode)?,
                None => false,
            };
    }
    if held {
        return Ok(());
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for table {}", rel.name)))
}

fn bind_table_copy(b: &mut Binder, stmt: &CopyStmt, name: &ObjectName, columns: &[Ident]) -> Result<BoundSource> {
    let is_from = stmt.is_from;
    let mut notices = Vec::new();
    let rel = match lookup_copy_relation(b, name, &mut notices)? {
        CopyRelation::Sequence(name) => {
            let side = if is_from { "to" } else { "from" };
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot copy {side} sequence \"{name}\"")));
        }
        CopyRelation::Relation(rel) => rel,
    };
    let table = if is_from && matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable) {
        // Only FROM reaches the DML target path; its own name notices replace ours.
        target_table::open_target_table(b, name, None, DmlKind::Copy, true).map_err(without_position)?.0
    } else {
        b.notices.append(&mut notices);
        target_table::build_target_table(b, rel, false)?
    };
    // `DoCopy` transforms WHERE before it looks at the options or the kind of the relation.
    let where_ = match &stmt.where_ {
        Some(e) => Some(bind_where(b, e, &table)?),
        None => None,
    };
    let rls = super::rls::rls_active(b, rel);
    if !matches!(rls, Ok(false)) {
        // PG `DoCopy` checks the privileges before it looks at the policies.
        require_copy_privilege(b, rel, columns, is_from)?;
    }
    let rls = rls?;
    if rls && is_from {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "COPY FROM not supported with row-level security")
            .with_hint("Use INSERT statements instead."));
    }
    let resolved = resolve_options(&stmt.options, is_from)?;
    // Under RLS a query is copied, which takes a partitioned table too.
    if !rls {
        let instead = is_from && rel.kind == RelKind::View && super::rule_rewrite::has_instead_of_trigger(b, rel.oid, DmlKind::Copy);
        check_copy_relation_kind(rel, is_from, instead)?;
    }
    let names: Vec<String> = columns.iter().map(|id| b.ident(id)).collect();
    let specs: Vec<ColSpec<'_>> = table
        .columns
        .iter()
        .map(|c| ColSpec {
            attnum: c.attnum,
            name: c.name.as_str(),
            dropped: c.dropped,
            generated: c.generated.is_some(),
        })
        .collect();
    let list = if names.is_empty() { None } else { Some(names.as_slice()) };
    let attnums = copy_attnums(&specs, Some(table.name.as_str()), list)?;
    if rls {
        // PG `DoCopy`: a table under RLS is copied through `SELECT ... FROM ONLY t`, so the policies
        // apply. The FORCE_* positions refer to the same column list.
        let names: Vec<&str> = attnums
            .iter()
            .filter_map(|a| table.columns.iter().find(|c| c.attnum == *a).map(|c| c.name.as_str()))
            .collect();
        let query = bind_rls_copy_query(b, rel.namespace, &rel.name, &names)?;
        let specs: Vec<ColSpec<'_>> = names
            .iter()
            .enumerate()
            .map(|(i, name)| ColSpec { attnum: (i + 1) as i16, name, dropped: false, generated: false })
            .collect();
        let copied: Vec<i16> = specs.iter().map(|c| c.attnum).collect();
        let forces = resolve_forces(&specs, None, &copied, &resolved)?;
        return Ok((CopyTarget::Query(Box::new(BoundStatement::Query(Box::new(query)))), resolved, forces, where_));
    }
    let forces = resolve_forces(&specs, Some(table.name.as_str()), &attnums, &resolved)?;
    Ok((CopyTarget::Table { table: Box::new(table), columns: attnums }, resolved, forces, where_))
}

fn without_position(mut e: PgError) -> PgError {
    e.position = None;
    e
}

/// `COPY FROM ... WHERE cond`.
fn bind_where(b: &mut Binder, e: &Expr, table: &TargetTable) -> Result<BoundExpr> {
    let ec = ExprCtx { clause: ExprClause::CopyWhere, sublinks_ok: false, ..ExprCtx::where_() };
    let bound = super::expr::bind_boolean(b, e, ec, "WHERE")?;
    let mut refs = Vec::new();
    bound.collect_columns(0, &mut refs);
    let used: Vec<i16> = refs.iter().map(|c| c.attnum).collect();
    let whole_row = used.contains(&0);
    if let Some(c) = table.columns.iter().find(|c| !c.dropped && c.generated.is_some() && (whole_row || used.contains(&c.attnum))) {
        return Err(PgError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            "generated columns are not supported in COPY FROM WHERE conditions",
        )
        .with_detail(format!("Column \"{}\" is a generated column.", c.name)));
    }
    if used.iter().any(|a| *a < 0 && *a != super::scope::TABLEOID_ATTNUM) {
        return Err(PgError::unimplemented("SQL-42", "system columns in COPY FROM WHERE conditions"));
    }
    Ok(bound)
}

/// The statement inside `COPY (...) TO`.
fn bind_copy_query(b: &mut Binder, stmt: &Statement, overriding: Option<Overriding>) -> Result<(BoundStatement, Vec<RulePrivilege>)> {
    if let Statement::Query(q) = stmt
        && super::select::leftmost_select_into(&q.body).is_some() {
            return Err(not_supported("COPY (SELECT INTO) is not supported"));
        }
    b.overriding = overriding;
    let levels = super::rule_rewrite::bind_levels(b, |b| super::dispatch::bind_inner_statement(b, stmt, true))?;
    super::rule_rewrite::rewrite_copy_query(b, levels)
}

/// STDIN and STDOUT are interchangeable in PG's grammar; the direction selects the pipe (`DoCopy`: a
/// missing file name means stdin for FROM and stdout for TO).
fn copy_endpoint(target: &CopyTargetAst, is_from: bool) -> CopyEndpoint {
    match target {
        CopyTargetAst::Pipe if is_from => CopyEndpoint::Stdin,
        CopyTargetAst::Pipe => CopyEndpoint::Stdout,
        CopyTargetAst::File(name) => CopyEndpoint::File(name.clone()),
        CopyTargetAst::Program(command) => CopyEndpoint::Program(command.clone()),
    }
}

/// Resolve the table name the way `open_target_table` does, without relation-kind restrictions.
/// Returns the relation or the sequence name. Notices are pushed to `notices` (the caller decides).
fn lookup_copy_relation<'a>(
    b: &mut Binder<'a>,
    name: &ObjectName,
    notices: &mut Vec<PgError>,
) -> Result<CopyRelation<'a>> {
    let env: &'a CatalogEnv = b.env;
    let pos = b.pos(name);
    let qn = qual_name(name, b.src, pgarbor_types::TypeEnv::database_text(env).encoding, notices)?;
    if let Some(cat) = qn.catalog.as_deref()
        && cat != b.ctx.session.database.as_str() {
            let mut text = String::from(cat);
            if let Some(s) = qn.schema.as_deref() {
                text.push('.');
                text.push_str(s);
            }
            text.push('.');
            text.push_str(&qn.name);
            return Err(diag::cross_database_relation(&text, pos));
        }
    let schema = qn.schema.as_deref();
    let class = env.resolve_class(schema, &qn.name)?;
    if let ClassRef::Sequence(_) = class {
        return Ok(CopyRelation::Sequence(qn.name.clone()));
    }
    let rel = env.resolve_relation(schema, &qn.name)?;
    Ok(CopyRelation::Relation(rel))
}

const TRY_QUERY_VARIANT: &str = "Try the COPY (SELECT ...) TO variant.";

/// `SELECT <columns> FROM ONLY <schema>.<table>`, bound like any query (row-level security applies).
fn bind_rls_copy_query(b: &mut Binder, namespace: Oid, table: &str, columns: &[&str]) -> Result<BoundQuery> {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let schema = b
        .env
        .snapshot()
        .namespace(namespace)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal("binder: COPY relation has no schema"))?;
    let list: Vec<String> = columns.iter().map(|c| quote(c)).collect();
    let sql = format!("SELECT {} FROM ONLY {}.{}", list.join(", "), quote(&schema), quote(table));
    let crate::parser::Parsed::Ast(stmt) = crate::parser::parse_one(&sql)?.parsed else {
        return Err(PgError::internal("binder: COPY row-security query did not parse"));
    };
    let Statement::Query(q) = *stmt else {
        return Err(PgError::internal("binder: COPY row-security query is not a SELECT"));
    };
    select::bind_query(b, &q, &QueryCtx { top_level: true, ..QueryCtx::default() })
}

/// Relation-kind checks of `BeginCopyTo` (TO) and `CopyFrom` (FROM).
fn check_copy_relation_kind(rel: &Relation, is_from: bool, instead_of_insert: bool) -> Result<()> {
    let name = rel.name.as_str();
    let wrong = |msg: String| PgError::new(SqlState::WRONG_OBJECT_TYPE, msg);
    if is_from {
        return match rel.kind {
            RelKind::Table | RelKind::ForeignTable | RelKind::PartitionedTable => Ok(()),
            // PG `BeginCopyFrom`: a view takes rows only through its INSTEAD OF INSERT row triggers.
            RelKind::View if instead_of_insert => Ok(()),
            RelKind::View => Err(wrong(format!("cannot copy to view \"{name}\""))
                .with_hint("To enable copying to a view, provide an INSTEAD OF INSERT trigger.")),
            RelKind::MatView => Err(wrong(format!("cannot copy to materialized view \"{name}\""))),
            _ => Err(wrong(format!("cannot copy to non-table relation \"{name}\""))),
        };
    }
    match rel.kind {
        RelKind::Table => Ok(()),
        RelKind::View => Err(wrong(format!("cannot copy from view \"{name}\"")).with_hint(TRY_QUERY_VARIANT)),
        RelKind::MatView => {
            let populated = rel.view.as_ref().map(|v| v.populated).unwrap_or(true);
            if populated {
                Ok(())
            } else {
                Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot copy from unpopulated materialized view \"{name}\""),
                )
                .with_hint("Use the REFRESH MATERIALIZED VIEW command."))
            }
        }
        RelKind::ForeignTable => {
            Err(wrong(format!("cannot copy from foreign table \"{name}\"")).with_hint(TRY_QUERY_VARIANT))
        }
        RelKind::PartitionedTable => {
            Err(wrong(format!("cannot copy from partitioned table \"{name}\"")).with_hint(TRY_QUERY_VARIANT))
        }
        _ => Err(wrong(format!("cannot copy from non-table relation \"{name}\""))),
    }
}

/// `CopyGetAttnums`: column list -> attnums. No list means all live, non-generated columns.
fn copy_attnums(cols: &[ColSpec<'_>], rel: Option<&str>, names: Option<&[String]>) -> Result<Vec<i16>> {
    let names = match names {
        Some(n) if !n.is_empty() => n,
        _ => {
            return Ok(cols.iter().filter(|c| !c.dropped && !c.generated).map(|c| c.attnum).collect());
        }
    };
    let mut out: Vec<i16> = Vec::with_capacity(names.len());
    for name in names {
        let found = cols.iter().find(|c| !c.dropped && c.name == name.as_str());
        let attnum = match found {
            Some(c) if c.generated => {
                return Err(PgError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("column \"{name}\" is a generated column"),
                )
                .with_detail("Generated columns cannot be used in COPY."));
            }
            Some(c) => c.attnum,
            None => {
                let msg = match rel {
                    Some(r) => format!("column \"{name}\" of relation \"{r}\" does not exist"),
                    None => format!("column \"{name}\" does not exist"),
                };
                return Err(PgError::new(SqlState::UNDEFINED_COLUMN, msg));
            }
        };
        if out.contains(&attnum) {
            return Err(PgError::new(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{name}\" specified more than once"),
            ));
        }
        out.push(attnum);
    }
    Ok(out)
}

/// Attnums of FORCE_QUOTE, FORCE_NOT_NULL and FORCE_NULL (empty when not given).
#[derive(Debug, Default, PartialEq, Eq)]
struct ForceColumns {
    quote: Vec<i16>,
    not_null: Vec<i16>,
    null: Vec<i16>,
    convert: Option<Vec<i16>>,
}

/// `BeginCopyTo` / `BeginCopyFrom`: each listed column must be one that this COPY transfers (`copied`).
fn resolve_forces(cols: &[ColSpec<'_>], rel: Option<&str>, copied: &[i16], opts: &ResolvedOptions) -> Result<ForceColumns> {
    let resolve = |set: &Option<ColumnSet>, option: &str| -> Result<Vec<i16>> {
        let names = match set {
            None => return Ok(Vec::new()),
            Some(ColumnSet::All) => return Ok(copied.to_vec()),
            Some(ColumnSet::Names(names)) => names,
        };
        let attnums = copy_attnums(cols, rel, Some(names))?;
        for (attnum, name) in attnums.iter().zip(names) {
            if !copied.contains(attnum) {
                return Err(PgError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("{option} column \"{name}\" not referenced by COPY"),
                ));
            }
        }
        Ok(attnums)
    };
    Ok(ForceColumns {
        quote: resolve(&opts.force_quote, "FORCE_QUOTE")?,
        not_null: resolve(&opts.force_not_null, "FORCE_NOT_NULL")?,
        null: resolve(&opts.force_null, "FORCE_NULL")?,
        convert: match &opts.convert_selectively {
            None => None,
            // `CopyGetAttnums` on the list; an empty list converts no column at all.
            Some(_) => Some(resolve(&opts.convert_selectively, "selected")?),
        },
    })
}

fn invalid_value(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

fn syntax_error(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, msg)
}

fn not_supported(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg)
}

/// `ENCODING` value: the canonical name of an encoding.
fn canonical_encoding(name: &str) -> Result<String> {
    let encoding = encoding_id(name).ok_or_else(|| invalid_value("argument to option \"encoding\" must be a valid encoding name"))?;
    Ok(name_of(encoding).to_string())
}

impl CopyOptionAst {
    /// `defGetString`.
    fn string(&self) -> Result<String> {
        match &self.arg {
            None => Err(syntax_error(format!("{} requires a parameter", self.name))),
            Some(CopyArg::Text(s) | CopyArg::Number(s)) => Ok(s.clone()),
            Some(CopyArg::Star) => Ok("*".to_string()),
            Some(CopyArg::List(items)) => Ok(items.join(".")),
        }
    }

    /// The Boolean spellings of `defGetBoolean`; `None` for anything else.
    fn as_bool(&self) -> Option<bool> {
        match &self.arg {
            None => Some(true),
            Some(CopyArg::Number(n)) => match n.as_str() {
                "0" => Some(false),
                "1" => Some(true),
                _ => None,
            },
            Some(CopyArg::Text(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "on" => Some(true),
                "false" | "off" => Some(false),
                _ => None,
            },
            Some(CopyArg::Star | CopyArg::List(_)) => None,
        }
    }

    fn boolean(&self) -> Result<bool> {
        self.as_bool().ok_or_else(|| syntax_error(format!("{} requires a Boolean value", self.name)))
    }

    /// `defGetCopyHeaderChoice`.
    fn header(&self, is_from: bool) -> Result<Header> {
        if let Some(on) = self.as_bool() {
            return Ok(if on { Header::Yes } else { Header::No });
        }
        match &self.arg {
            Some(CopyArg::Text(s)) if s.eq_ignore_ascii_case("match") => {
                if is_from {
                    Ok(Header::Match)
                } else {
                    Err(not_supported("cannot use \"match\" with HEADER in COPY TO"))
                }
            }
            _ => Err(syntax_error(format!("{} requires a Boolean value or \"match\"", self.name))),
        }
    }

    fn convert_columns(&self) -> Result<ColumnSet> {
        match &self.arg {
            None => Ok(ColumnSet::Names(Vec::new())),
            Some(CopyArg::List(names)) => Ok(ColumnSet::Names(names.clone())),
            _ => Err(diag::with_position(
                invalid_value(format!("argument to option \"{}\" must be a list of column names", self.name)),
                self.pos,
            )),
        }
    }

    fn columns(&self) -> Result<ColumnSet> {
        match &self.arg {
            Some(CopyArg::Star) => Ok(ColumnSet::All),
            Some(CopyArg::List(names)) => Ok(ColumnSet::Names(names.clone())),
            _ => {
                let msg = format!("argument to option \"{}\" must be a list of column names", self.name);
                Err(diag::with_position(invalid_value(msg), self.pos))
            }
        }
    }

    /// `defGetCopyOnErrorChoice`: is it IGNORE?
    fn on_error(&self, is_from: bool) -> Result<bool> {
        if !is_from {
            return Err(diag::with_position(invalid_value("COPY ON_ERROR cannot be used with COPY TO"), self.pos));
        }
        if self.arg.is_none() {
            return Ok(false);
        }
        let value = self.string()?;
        match value.to_ascii_lowercase().as_str() {
            "stop" => Ok(false),
            "ignore" => Ok(true),
            _ => Err(diag::with_position(invalid_value(format!("COPY ON_ERROR \"{value}\" not recognized")), self.pos)),
        }
    }

    /// `defGetCopyLogVerbosityChoice`.
    fn log_verbosity(&self) -> Result<CopyLogVerbosity> {
        if self.arg.is_none() {
            return Ok(CopyLogVerbosity::Default);
        }
        let value = self.string()?;
        match value.to_ascii_lowercase().as_str() {
            "silent" => Ok(CopyLogVerbosity::Silent),
            "default" => Ok(CopyLogVerbosity::Default),
            "verbose" => Ok(CopyLogVerbosity::Verbose),
            _ => Err(diag::with_position(invalid_value(format!("COPY LOG_VERBOSITY \"{value}\" not recognized")), self.pos)),
        }
    }

    /// `defGetCopyRejectLimitOption`.
    fn reject_limit(&self) -> Result<i64> {
        let text = match &self.arg {
            Some(CopyArg::Text(s) | CopyArg::Number(s)) => s,
            _ => return Err(syntax_error(format!("{} requires a numeric value", self.name))),
        };
        let limit: i64 = pgarbor_types::scalar::int::parse_int8(text)?;
        if limit <= 0 {
            return Err(invalid_value(format!("REJECT_LIMIT ({limit}) must be greater than zero")));
        }
        Ok(limit)
    }
}

/// Store the value of an option that may be given once.
fn set_once<T>(slot: &mut Option<T>, value: Result<T>, opt: &CopyOptionAst) -> Result<()> {
    if slot.is_some() {
        return Err(diag::syntax("conflicting or redundant options", opt.pos));
    }
    *slot = Some(value?);
    Ok(())
}

/// `ProcessCopyOptions`: the options one by one, the defaults, then the checks between options in the same
/// order as PG 18.6 `copy.c`.
fn resolve_options(options: &[CopyOptionAst], is_from: bool) -> Result<ResolvedOptions> {
    let mut format: Option<CopyFormat> = None;
    let mut freeze: Option<bool> = None;
    let mut delim: Option<String> = None;
    let mut null_print: Option<String> = None;
    let mut default_print: Option<String> = None;
    let mut header: Option<Header> = None;
    let mut quote: Option<String> = None;
    let mut escape: Option<String> = None;
    let mut force_quote: Option<ColumnSet> = None;
    let mut force_not_null: Option<ColumnSet> = None;
    let mut force_null: Option<ColumnSet> = None;
    let mut convert_selectively: Option<ColumnSet> = None;
    let mut encoding: Option<String> = None;
    let mut on_error: Option<bool> = None;
    let mut log_verbosity: Option<CopyLogVerbosity> = None;
    let mut reject_limit: Option<i64> = None;

    for opt in options {
        match opt.name.as_str() {
            "format" => {
                let value = opt.string().and_then(|f| match f.as_str() {
                    "text" => Ok(CopyFormat::Text),
                    "csv" => Ok(CopyFormat::Csv),
                    "binary" => Ok(CopyFormat::Binary),
                    _ => Err(diag::with_position(invalid_value(format!("COPY format \"{f}\" not recognized")), opt.pos)),
                });
                set_once(&mut format, value, opt)?;
            }
            "freeze" => set_once(&mut freeze, opt.boolean(), opt)?,
            "delimiter" => set_once(&mut delim, opt.string(), opt)?,
            "null" => set_once(&mut null_print, opt.string(), opt)?,
            "default" => set_once(&mut default_print, opt.string(), opt)?,
            "header" => set_once(&mut header, opt.header(is_from), opt)?,
            "quote" => set_once(&mut quote, opt.string(), opt)?,
            "escape" => set_once(&mut escape, opt.string(), opt)?,
            "force_quote" => set_once(&mut force_quote, opt.columns(), opt)?,
            "force_not_null" => set_once(&mut force_not_null, opt.columns(), opt)?,
            "force_null" => set_once(&mut force_null, opt.columns(), opt)?,
            // `convert_selectively` takes a list that may be empty or omitted (PG `copy.c`).
            "convert_selectively" => set_once(&mut convert_selectively, opt.convert_columns(), opt)?,
            "encoding" => {
                let value = opt.string().and_then(|name| {
                    canonical_encoding(&name).map_err(|e| diag::with_position(e, opt.pos))
                });
                set_once(&mut encoding, value, opt)?;
            }
            "on_error" => set_once(&mut on_error, opt.on_error(is_from), opt)?,
            "log_verbosity" => set_once(&mut log_verbosity, opt.log_verbosity(), opt)?,
            "reject_limit" => set_once(&mut reject_limit, opt.reject_limit(), opt)?,
            other => return Err(diag::syntax(format!("option \"{other}\" not recognized"), opt.pos)),
        }
    }

    let format = format.unwrap_or(CopyFormat::Text);
    let csv = format == CopyFormat::Csv;
    let binary = format == CopyFormat::Binary;
    let header = header.unwrap_or(Header::No);
    let freeze = freeze.unwrap_or(false);
    let on_error_ignore = on_error.unwrap_or(false);

    // Incompatible with BINARY (checked before the defaults are inserted).
    if binary {
        for (given, name) in [(&delim, "DELIMITER"), (&null_print, "NULL"), (&default_print, "DEFAULT")] {
            if given.is_some() {
                return Err(syntax_error(format!("cannot specify {name} in BINARY mode")));
            }
        }
    }

    // Defaults for omitted options.
    let delimiter = delim.unwrap_or_else(|| if csv { ",".to_string() } else { "\t".to_string() });
    let null_string = null_print.unwrap_or_else(|| if csv { String::new() } else { "\\N".to_string() });
    let quote_eff: String = quote.clone().unwrap_or_else(|| "\"".to_string());
    let escape_eff: String = escape.clone().unwrap_or_else(|| quote_eff.clone());

    // Single-byte delimiter; no line terminators; no characters that are unsafe in text mode.
    if delimiter.len() != 1 {
        return Err(not_supported("COPY delimiter must be a single one-byte character"));
    }
    if delimiter.contains(['\r', '\n']) {
        return Err(invalid_value("COPY delimiter cannot be newline or carriage return"));
    }
    if null_string.contains(['\r', '\n']) {
        return Err(invalid_value("COPY null representation cannot use newline or carriage return"));
    }
    if default_print.as_ref().is_some_and(|d| d.contains(['\r', '\n'])) {
        return Err(invalid_value("COPY default representation cannot use newline or carriage return"));
    }
    let delim_char: char = delimiter.chars().next().unwrap_or('\t');
    if !csv && "\\.abcdefghijklmnopqrstuvwxyz0123456789".contains(delim_char) {
        return Err(invalid_value(format!("COPY delimiter cannot be \"{delimiter}\"")));
    }

    // HEADER: BINARY mode rejects a true header; QUOTE and ESCAPE need CSV mode and one byte.
    if binary && header != Header::No {
        return Err(not_supported("cannot specify HEADER in BINARY mode"));
    }
    if !csv && quote.is_some() {
        return Err(not_supported("COPY QUOTE requires CSV mode"));
    }
    if csv && quote_eff.len() != 1 {
        return Err(not_supported("COPY quote must be a single one-byte character"));
    }
    if csv && delimiter.as_bytes().first() == quote_eff.as_bytes().first() {
        return Err(invalid_value("COPY delimiter and quote must be different"));
    }
    if !csv && escape.is_some() {
        return Err(not_supported("COPY ESCAPE requires CSV mode"));
    }
    if csv && escape_eff.len() != 1 {
        return Err(not_supported("COPY escape must be a single one-byte character"));
    }

    // FORCE_* lists.
    if !csv && force_quote.is_some() {
        return Err(not_supported("COPY FORCE_QUOTE requires CSV mode"));
    }
    if force_quote.is_some() && is_from {
        return Err(not_supported("COPY FORCE_QUOTE cannot be used with COPY FROM"));
    }
    for (given, name) in [(&force_not_null, "FORCE_NOT_NULL"), (&force_null, "FORCE_NULL")] {
        if !csv && given.is_some() {
            return Err(not_supported(format!("COPY {name} requires CSV mode")));
        }
        if given.is_some() && !is_from {
            return Err(invalid_value(format!("COPY {name} cannot be used with COPY TO")));
        }
    }

    // The delimiter and the CSV quote must not appear in the NULL string.
    let quote_char = quote_eff.chars().next().unwrap_or('"');
    if null_string.contains(delim_char) {
        return Err(invalid_value("COPY delimiter character must not appear in the NULL specification"));
    }
    if csv && null_string.contains(quote_char) {
        return Err(invalid_value("CSV quote character must not appear in the NULL specification"));
    }

    if freeze && !is_from {
        return Err(invalid_value("COPY FREEZE cannot be used with COPY TO"));
    }

    if let Some(default) = &default_print {
        if !is_from {
            return Err(not_supported("COPY DEFAULT cannot be used with COPY TO"));
        }
        if default.contains(delim_char) {
            return Err(not_supported("COPY delimiter character must not appear in the DEFAULT specification"));
        }
        if csv && default.contains(quote_char) {
            return Err(not_supported("CSV quote character must not appear in the DEFAULT specification"));
        }
        if *default == null_string {
            return Err(not_supported("NULL specification and DEFAULT specification cannot be the same"));
        }
    }

    if binary && on_error_ignore {
        return Err(syntax_error("only ON_ERROR STOP is allowed in BINARY mode"));
    }
    if reject_limit.is_some() && !on_error_ignore {
        return Err(invalid_value("COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE"));
    }

    Ok(ResolvedOptions {
        format,
        delimiter: delim_char,
        null_string,
        default_string: default_print,
        header,
        quote: quote_char,
        escape: escape_eff.chars().next().unwrap_or('"'),
        encoding,
        freeze,
        force_quote,
        force_not_null,
        force_null,
        convert_selectively,
        on_error_ignore,
        log_verbosity: log_verbosity.unwrap_or(CopyLogVerbosity::Default),
        reject_limit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(r: Result<ResolvedOptions>) -> ResolvedOptions {
        match r {
            Ok(v) => v,
            Err(e) => panic!("unexpected error: {} ({})", e.message, e.sqlstate.code()),
        }
    }

    fn err(r: Result<ResolvedOptions>) -> PgError {
        match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        }
    }

    fn opt(name: &str, arg: Option<CopyArg>) -> CopyOptionAst {
        CopyOptionAst { name: name.to_string(), arg, pos: Some(7) }
    }

    fn text(name: &str, value: &str) -> CopyOptionAst {
        opt(name, Some(CopyArg::Text(value.to_string())))
    }

    fn flag(name: &str) -> CopyOptionAst {
        opt(name, None)
    }

    fn list(name: &str, items: &[&str]) -> CopyOptionAst {
        opt(name, Some(CopyArg::List(items.iter().map(|s| s.to_string()).collect())))
    }

    fn col(attnum: i16, name: &'static str, dropped: bool, generated: bool) -> ColSpec<'static> {
        ColSpec { attnum, name, dropped, generated }
    }

    #[test]
    fn text_defaults() {
        let r = ok(resolve_options(&[], true));
        assert_eq!(r.format, CopyFormat::Text);
        assert_eq!(r.delimiter, '\t');
        assert_eq!(r.null_string, "\\N");
        assert_eq!(r.header, Header::No);
        assert_eq!(r.quote, '"');
        assert_eq!(r.escape, '"');
        assert_eq!(r.encoding, None);
        assert!(!r.freeze);
    }

    #[test]
    fn csv_defaults_and_header() {
        let defs = vec![text("format", "csv"), flag("header")];
        let r = ok(resolve_options(&defs, false));
        assert_eq!(r.format, CopyFormat::Csv);
        assert_eq!(r.delimiter, ',');
        assert_eq!(r.null_string, "");
        assert_eq!(r.header, Header::Yes);
        assert_eq!(r.quote, '"');
        assert_eq!(r.escape, '"');
    }

    #[test]
    fn header_is_allowed_in_text_mode() {
        let r = ok(resolve_options(&[flag("header")], false));
        assert_eq!(r.format, CopyFormat::Text);
        assert_eq!(r.header, Header::Yes);
    }

    #[test]
    fn quote_requires_csv() {
        let e = err(resolve_options(&[text("quote", "'")], true));
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "COPY QUOTE requires CSV mode");
    }

    #[test]
    fn escape_requires_csv() {
        let e = err(resolve_options(&[text("escape", "\\")], false));
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "COPY ESCAPE requires CSV mode");
    }

    #[test]
    fn binary_rejects_delimiter_and_null() {
        let defs = vec![text("format", "binary"), text("delimiter", ",")];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "cannot specify DELIMITER in BINARY mode");
        let defs = vec![text("format", "binary"), text("null", "x")];
        assert_eq!(err(resolve_options(&defs, true)).message, "cannot specify NULL in BINARY mode");
    }

    #[test]
    fn duplicate_option_conflicts() {
        let defs = vec![text("format", "csv"), text("format", "text")];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "conflicting or redundant options");
    }

    #[test]
    fn unknown_format() {
        let e = err(resolve_options(&[text("format", "xml")], true));
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "COPY format \"xml\" not recognized");
    }

    #[test]
    fn delimiter_rules() {
        let e = err(resolve_options(&[text("delimiter", "ab")], true));
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "COPY delimiter must be a single one-byte character");
        let e = err(resolve_options(&[text("delimiter", "a")], true));
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "COPY delimiter cannot be \"a\"");
        // Letters are allowed as delimiters in CSV mode.
        let defs = vec![text("format", "csv"), text("delimiter", "a")];
        assert_eq!(ok(resolve_options(&defs, true)).delimiter, 'a');
    }

    #[test]
    fn csv_delimiter_must_differ_from_quote() {
        let defs = vec![text("format", "csv"), text("delimiter", "|"), text("quote", "|")];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "COPY delimiter and quote must be different");
    }

    #[test]
    fn null_must_not_contain_delimiter() {
        let defs = vec![text("format", "csv"), text("null", ",")];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.message, "COPY delimiter character must not appear in the NULL specification");
        let defs = vec![text("format", "csv"), text("null", "\"")];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.message, "CSV quote character must not appear in the NULL specification");
    }

    #[test]
    fn freeze_and_direction_rules() {
        let e = err(resolve_options(&[flag("freeze")], false));
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "COPY FREEZE cannot be used with COPY TO");
        assert!(ok(resolve_options(&[flag("freeze")], true)).freeze);
        let defs = vec![text("format", "csv"), list("force_quote", &["a"])];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "COPY FORCE_QUOTE cannot be used with COPY FROM");
        let defs = vec![text("format", "csv"), list("force_null", &["a"])];
        assert_eq!(err(resolve_options(&defs, false)).message, "COPY FORCE_NULL cannot be used with COPY TO");
    }

    #[test]
    fn convert_selectively_is_given_once() {
        // PG `copy.c`: a second convert_selectively is errorConflictingDefElem.
        let defs = vec![list("convert_selectively", &["a"]), list("convert_selectively", &["b"])];
        let e = err(resolve_options(&defs, true));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "conflicting or redundant options");
        let r = ok(resolve_options(&[flag("convert_selectively")], true));
        assert_eq!(r.convert_selectively, Some(ColumnSet::Names(Vec::new())));
    }

    #[test]
    fn encodings() {
        let r = ok(resolve_options(&[text("encoding", "utf-8")], true));
        assert_eq!(r.encoding.as_deref(), Some("UTF8"));
        let r = ok(resolve_options(&[text("encoding", "iso-8859-1")], true));
        assert_eq!(r.encoding.as_deref(), Some("LATIN1"));
        let e = err(resolve_options(&[text("encoding", "nonsense")], true));
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }

    #[test]
    fn column_list_resolution() {
        let specs = vec![
            col(1, "a", false, false),
            col(2, "dropped", true, false),
            col(3, "g", false, true),
            col(4, "b", false, false),
        ];
        // Default list: live, non-generated columns.
        assert_eq!(copy_attnums(&specs, Some("t"), None).expect("default"), vec![1, 4]);
        // Explicit list keeps the given order.
        let names = vec!["b".to_string(), "a".to_string()];
        assert_eq!(copy_attnums(&specs, Some("t"), Some(names.as_slice())).expect("explicit"), vec![4, 1]);
        // Unknown column.
        let names = vec!["x".to_string()];
        let e = copy_attnums(&specs, Some("t"), Some(names.as_slice())).err().expect("unknown");
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(e.message, "column \"x\" of relation \"t\" does not exist");
        // Generated column.
        let names = vec!["g".to_string()];
        let e = copy_attnums(&specs, Some("t"), Some(names.as_slice())).err().expect("generated");
        assert_eq!(e.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(e.message, "column \"g\" is a generated column");
        assert_eq!(e.detail.as_deref(), Some("Generated columns cannot be used in COPY."));
        // Duplicate column.
        let names = vec!["a".to_string(), "a".to_string()];
        let e = copy_attnums(&specs, None, Some(names.as_slice())).err().expect("duplicate");
        assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
        assert_eq!(e.message, "column \"a\" specified more than once");
        // Without a relation name (COPY (query)).
        let names = vec!["zz".to_string()];
        let e = copy_attnums(&specs, None, Some(names.as_slice())).err().expect("query unknown");
        assert_eq!(e.message, "column \"zz\" does not exist");
    }

    #[test]
    fn endpoints_follow_direction() {
        assert_eq!(copy_endpoint(&CopyTargetAst::Pipe, false), CopyEndpoint::Stdout);
        assert_eq!(copy_endpoint(&CopyTargetAst::Pipe, true), CopyEndpoint::Stdin);
        assert_eq!(copy_endpoint(&CopyTargetAst::File("f".to_string()), true), CopyEndpoint::File("f".to_string()));
    }

    #[test]
    fn option_values_and_positions() {
        // `defGetBoolean` takes the full words only.
        assert_eq!(err(resolve_options(&[text("header", "t")], false)).message, "header requires a Boolean value or \"match\"");
        assert_eq!(ok(resolve_options(&[text("header", "MATCH")], true)).header, Header::Match);
        assert_eq!(err(resolve_options(&[text("header", "match")], false)).message, "cannot use \"match\" with HEADER in COPY TO");
        assert_eq!(err(resolve_options(&[flag("format")], false)).message, "format requires a parameter");
        let e = err(resolve_options(&[text("force_quote", "a")], false));
        assert_eq!((e.message.as_str(), e.position), ("argument to option \"force_quote\" must be a list of column names", Some(7)));
        let e = err(resolve_options(&[flag("zork")], false));
        assert_eq!((e.message.as_str(), e.position), ("option \"zork\" not recognized", Some(7)));
        let e = err(resolve_options(&[text("on_error", "stop")], false));
        assert_eq!((e.message.as_str(), e.position), ("COPY ON_ERROR cannot be used with COPY TO", Some(7)));
    }

    #[test]
    fn default_and_reject_limit_rules() {
        let e = err(resolve_options(&[text("default", "\\N")], true));
        assert_eq!(e.message, "NULL specification and DEFAULT specification cannot be the same");
        let e = err(resolve_options(&[text("default", "x")], false));
        assert_eq!(e.message, "COPY DEFAULT cannot be used with COPY TO");
        let limit = |n: &str| opt("reject_limit", Some(CopyArg::Number(n.to_string())));
        assert_eq!(err(resolve_options(&[limit("0")], true)).message, "REJECT_LIMIT (0) must be greater than zero");
        assert_eq!(err(resolve_options(&[limit("3")], true)).message, "COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE");
        let r = ok(resolve_options(&[limit("3"), text("on_error", "ignore")], true));
        assert_eq!((r.on_error_ignore, r.reject_limit), (true, Some(3)));
    }

    #[test]
    fn forced_columns_must_be_copied() {
        let specs = vec![col(1, "a", false, false), col(2, "b", false, false)];
        let r = ok(resolve_options(&[text("format", "csv"), list("force_quote", &["b"])], false));
        let e = resolve_forces(&specs, Some("t"), &[1], &r).expect_err("b is not copied");
        assert_eq!(e.message, "FORCE_QUOTE column \"b\" not referenced by COPY");
        assert_eq!(resolve_forces(&specs, Some("t"), &[1, 2], &r).expect("copied").quote, vec![2]);
    }

    #[test]
    fn copy_where_allows_tableoid_but_rejects_other_system_columns() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::testing;
        use pgarbor_types::context::IoConfig;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        let (_oid, env) = testing::run(&mut kv, &env, |txn| {
            let spec = CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "copy_sys_t".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            txn.create_table(&spec).map(|_| ())
        })?;
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = crate::bind(&crate::parse_one("COPY copy_sys_t FROM STDIN WHERE tableoid = 1234")?, &ctx)?;
        assert!(matches!(bound.statement, crate::ir::BoundStatement::Copy(_)));
        let err = crate::bind(&crate::parse_one("COPY copy_sys_t FROM STDIN WHERE ctid = '(0,1)'")?, &ctx)
            .expect_err("ctid still unimplemented");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        Ok(())
    }
}
