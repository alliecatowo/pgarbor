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
use sqlparser::ast::{Expr, Ident, ObjectName, Statement};

use super::context::{Binder, ExprCtx};
use super::select::{self, QueryCtx};
use super::target_table::{self, DmlKind};
use crate::diag::{self, ExprClause};
#[cfg(test)]
use crate::extra_stmt::CopyArg;
use crate::extra_stmt::{CopyOptionAst, CopySourceAst, CopyStmt, CopyTargetAst};
use crate::ir::stmt::{CopyLogVerbosity, Overriding, RulePrivilege};
use crate::ir::{
    BoundCopy, BoundExpr, BoundQuery, BoundStatement, CopyDirection, CopyEndpoint, CopyFormat, CopyOptions, CopyTarget,
    TargetTable,
};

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
        CopySourceAst::Query { statement, overriding, cte_overriding, table_layout } => {
            b.cte_overriding = cte_overriding.clone();
            // `DoCopy` reads the options only after the relation checks; a query has none, and
            // `BeginCopyTo` reads them before it analyzes the query.
            let resolved = resolve_options(&stmt.options, false)?;
            let outer_layout = std::mem::replace(&mut b.table_layout, table_layout.as_deref().cloned());
            let copy_res = bind_copy_query(b, statement, *overriding);
            b.table_layout = outer_layout;
            let (bound, rule_requires) = copy_res?;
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
    let instead_of_view = is_from
        && rel.kind == RelKind::View
        && super::rule_rewrite::has_instead_of_trigger(b, rel.oid, DmlKind::Copy);
    let table = if is_from && (matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable) || instead_of_view) {
        // Only FROM reaches the DML target path; its own name notices replace ours.
        target_table::open_target_table(b, name, None, DmlKind::Copy, true).map_err(without_position)?.0
    } else {
        b.notices.append(&mut notices);
        target_table::build_target_table(b, rel, is_from)?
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
        check_copy_relation_kind(rel, is_from, instead_of_view)?;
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
    let qn = crate::names::qual_name_with_layout(
        name,
        b.src,
        pgarbor_types::TypeEnv::database_text(env).encoding,
        b.table_layout.as_ref(),
        notices,
    )?;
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
    let raw = crate::parser::parse_one(&sql)?;
    let crate::parser::Parsed::Ast(stmt) = raw.parsed else {
        return Err(PgError::internal("binder: COPY row-security query did not parse"));
    };
    let Statement::Query(q) = *stmt else {
        return Err(PgError::internal("binder: COPY row-security query is not a SELECT"));
    };
    let outer_layout = std::mem::replace(&mut b.table_layout, raw.table_layout);
    let out = select::bind_query(b, &q, &QueryCtx { top_level: true, ..QueryCtx::default() });
    b.table_layout = outer_layout;
    out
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

#[path = "copy_options.rs"]
mod options;
use options::{not_supported, resolve_options};

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;

#[cfg(test)]
mod copy_from_tests {
    use super::*;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, ViewSpec};
    use pgarbor_catalog::ddl::trigger::TriggerSpec;
    use pgarbor_catalog::model::{Persistence, StoredExpr, Trigger, TriggerEnabled, TriggerEvent, TriggerTiming};
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    fn stored(sql: &str) -> StoredExpr {
        StoredExpr {
            sql: sql.into(), depends_on: Vec::new(), generated_aliases: Vec::new(),
            bound: None, casts: Vec::new(), xml_names: Vec::new(), shapes: Vec::new(), null_const: false,
        }
    }

    #[test]
    fn copy_where_binds_system_cols_and_view_binds_defaults() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |txn| {
            let cols = vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)];
            txn.create_table(&CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE, name: "t".into(), owner: 10,
                kind: RelKind::Table, persistence: Persistence::Permanent, columns: cols.clone(),
                constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
                inherits: Vec::new(), extra: Default::default(),
            })?;
            let view = txn.create_view(&ViewSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE, name: "v".into(), owner: 10,
                columns: cols, query: stored("SELECT a, b FROM public.t"), or_replace: false,
                materialized: false, access_method: None, tablespace: None, populated: true,
                options: Vec::new(), check_option: None, if_not_exists: false,
            })?.expect("view oid");
            txn.set_column_default(view, "b", Some(stored("42")))?;
            txn.create_trigger(&TriggerSpec {
                trigger: Trigger {
                    oid: 0, relation: view, function: 0, name: "tr_ins".into(),
                    events: vec![TriggerEvent::Insert], timing: TriggerTiming::InsteadOf, row: true,
                    columns: Vec::new(), args: Vec::new(), when: None, old_table: None, new_table: None,
                    constraint: 0, constraint_relation: 0, deferrable: false, initially_deferred: false,
                    enabled: TriggerEnabled::Origin, parent: 0,
                },
                columns: Vec::new(), constraint_trigger: false, or_replace: false,
            })?;
            Ok(())
        })?;
        let ctx = crate::binder::BindContext {
            env: &env, session: crate::binder::BindSession { database: "postgres".into() },
            io_config: IoConfig::default(), statement_timestamp: 0,
            declared_params: Vec::new(), transform_null_equals: false,
        };
        for sql in [
            "COPY t FROM STDIN WHERE ctid = '(4294967295,0)'",
            "COPY t FROM STDIN WHERE xmin = 1",
        ] {
            let bound = crate::bind(&crate::parse_one(sql)?, &ctx)?;
            assert!(matches!(bound.statement, BoundStatement::Copy(_)), "{sql}");
        }
        let bound = crate::bind(&crate::parse_one("COPY v(a) FROM STDIN")?, &ctx)?;
        let BoundStatement::Copy(cp) = bound.statement else { panic!("expected Copy") };
        let CopyTarget::Table { table, .. } = cp.target else { panic!("expected Table target") };
        assert!(table.columns.iter().find(|c| c.name == "b").expect("col b").default.is_some());
        Ok(())
    }

    #[test]
    fn open_target_table_allows_copy_to_instead_of_view_only() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |txn| {
            let cols = vec![ColumnSpec::new("a", TypeId::INT4)];
            txn.create_table(&CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE, name: "tb".into(), owner: 10,
                kind: RelKind::Table, persistence: Persistence::Permanent, columns: cols.clone(),
                constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
                inherits: Vec::new(), extra: Default::default(),
            })?;
            let mk = |n: &str| ViewSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE, name: n.into(), owner: 10,
                columns: cols.clone(), query: stored("SELECT a FROM public.tb"), or_replace: false,
                materialized: false, access_method: None, tablespace: None, populated: true,
                options: Vec::new(), check_option: None, if_not_exists: false,
            };
            txn.create_view(&mk("v_plain"))?;
            let vt = txn.create_view(&mk("v_trig"))?.expect("v_trig");
            txn.set_column_default(vt, "a", Some(stored("7")))?;
            txn.create_trigger(&TriggerSpec {
                trigger: Trigger {
                    oid: 0, relation: vt, function: 0, name: "tr_i".into(),
                    events: vec![TriggerEvent::Insert], timing: TriggerTiming::InsteadOf, row: true,
                    columns: Vec::new(), args: Vec::new(), when: None, old_table: None, new_table: None,
                    constraint: 0, constraint_relation: 0, deferrable: false, initially_deferred: false,
                    enabled: TriggerEnabled::Origin, parent: 0,
                },
                columns: Vec::new(), constraint_trigger: false, or_replace: false,
            })?;
            Ok(())
        })?;
        let ctx = crate::binder::BindContext {
            env: &env, session: crate::binder::BindSession { database: "postgres".into() },
            io_config: IoConfig::default(), statement_timestamp: 0,
            declared_params: Vec::new(), transform_null_equals: false,
        };
        let open = |name: &str| {
            let parsed = crate::parse_one(&format!("COPY {name} FROM STDIN"))?;
            let crate::parser::Parsed::Extra(crate::extra_stmt::ExtraStatement::Copy(c)) = parsed.parsed else {
                panic!("expected Copy");
            };
            let CopySourceAst::Table { name, .. } = c.source else { panic!("expected Table") };
            let mut b = Binder::new(&ctx, &parsed.source);
            b.scopes.push(crate::binder::scope::QueryScope::new(crate::binder::scope::ScopeKind::TableExpr));
            target_table::open_target_table(&mut b, &name, None, DmlKind::Copy, true)
        };
        let (tt, _) = open("v_trig")?;
        assert!(tt.columns[0].default.is_some());
        let err = open("v_plain").expect_err("plain view must fail");
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "cannot copy to view \"v_plain\"");
        Ok(())
    }
}
