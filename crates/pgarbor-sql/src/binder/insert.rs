//! INSERT (SQL-26). PG references: `analyze.c` (`transformInsertStmt`, `transformInsertRow`,
//! `checkInsertTargets`, `transformOnConflictClause` caller), `parse_target.c`
//! (`transformInsertRow`'s `transformAssignedExpr`), `rewriteHandler.c` (`rewriteTargetListIU`:
//! DEFAULT, identity and generated column rules), `parse_clause.c` (`transformOnConflictArbiter`).
//!
//! `bind_insert(b, ins)` (sqlparser `Insert`):
//! 1. Reject non-PostgreSQL options (42601/0A000 naming them): `or` (SQLite), `ignore`,
//!    `overwrite`, `partitioned`, `after_columns`, `priority`, `insert_alias`, `replace_into`,
//!    `output`, `settings`, `format_clause`, `multi_table_*`, `OnInsert::DuplicateKeyUpdate`,
//!    `TableObject::TableFunction`, `assignments` (MySQL `INSERT .. SET`).
//! 2. Push `ScopeKind::Insert`; open the target (`target_table::open_target_table`, `DmlKind::Insert`).
//!    Column list: each name must be a live column (42703 `column "x" of relation "t" does not exist`,
//!    `diag::column_of_relation_missing`); duplicates 42701 `column "x" specified more than once`
//!    (`column_specified_twice`); `INSERT INTO t(a.b)` subscripts/fields unsupported (0A000).
//!    No list -> all non-dropped columns in attnum order, generated ones included (oracle:
//!    `insert into g values (1)` works for `g(a int, b int generated always as (a*2) stored)` since
//!    fewer expressions fill only leading columns; `values (1,2)` fails with 428C9).
//! 3. Source:
//!    * `source: None` or `DEFAULT VALUES` -> `InsertSource::DefaultValues` (`columns` empty).
//!    * `SetExpr::Values(v)` -> `values::bind_values_body(b, v, Some(targets))` (the `DEFAULT` keyword
//!      allowed per cell). Cell count mismatch: 42601 `INSERT has more expressions than target columns`
//!      (position = first surplus cell) / `INSERT has more target columns than expressions`.
//!    * any other query -> `select::bind_query` with `QueryCtx { keep_unknown_outputs: true, .. }` while the
//!      INSERT target is hidden from the sub-select (`RangeEntry::visible = false`). Then the width check
//!      (`insert_too_many_expressions` / `insert_too_many_columns`), then per-column assignment
//!      coercion of the query's output: `unknown`-typed literal outputs are converted directly to the
//!      target column type (`insert into t(int_col) select 'x'` -> 22P02 at the literal, as PG);
//!      otherwise, when an output type differs from the column type, wrap the query in a coercing
//!      projection (a `BoundQuery` whose body is a SELECT over one `RangeKind::Subquery` entry with
//!      assignment-cast target expressions), as the `InsertSource::Query` IR doc promises.
//! 4. Per-column rules (PG `rewriteTargetListIU`), applied to the bound cells for VALUES sources and
//!    enforced by the executor for query sources through `TargetColumn` metadata:
//!    * identity `GENERATED ALWAYS`: a non-DEFAULT cell is 428C9 `cannot insert a non-DEFAULT value into
//!      column "id"` DETAIL `Column "id" is an identity column defined as GENERATED ALWAYS.` HINT `Use
//!      OVERRIDING SYSTEM VALUE to override.` unless `OVERRIDING SYSTEM VALUE`; with `OVERRIDING USER
//!      VALUE` the supplied value is ignored (default used);
//!    * stored generated column: any non-DEFAULT cell is 428C9 `cannot insert a non-DEFAULT value into
//!      column "g"` DETAIL `Column "g" is a generated column.`;
//!    * `DEFAULT` cell -> `SetToDefault{attnum}` (planner substitutes the default expression).
//!    For a query source the check applies to the column list (columns named in the list that are
//!    GENERATED ALWAYS identity or generated: same 428C9 error unless overriding).
//! 5. `ON CONFLICT`: `on_conflict::bind_on_conflict` (needs the target and column list).
//! 6. `RETURNING`: `returning::bind_returning` (columns of the target, plus `excluded` is NOT visible).
//! 7. Pop the scope; result `BoundStatement::Insert(Box<BoundInsert { target, range_table, ctes,
//!    columns, source, overriding, on_conflict, returning }>)`. `WITH` on the INSERT (`ins.source`'s
//!    own `with`, or the statement-level WITH in sqlparser's `Query` wrapping): `cte::bind_with` with
//!    `top_level = true`; the CTEs go to `BoundInsert::ctes`.
//! Privileges: `access.insert_cols` = target columns written; `select` for ON CONFLICT/RETURNING refs.
use pgarbor_catalog::model::IdentityKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Expr, Ident, Insert, ObjectName, OnInsert, Query, SetExpr, TableObject, Values};
use sqlparser::tokenizer::Span;

use super::context::{BoundArg, Binder};
use super::coerce;
use super::on_conflict;
use super::scope::{mark_access, AccessKind, QueryScope, ScopeKind};
use super::select::{self, QueryCtx};
use super::setop;
use super::target_table::{self, DmlKind};
use super::insert_target::{self, InsertCol};
use super::returning::bind_returning;
use super::values::{self, InsertTargetCol};
use super::rule_rewrite;
use crate::diag;
use crate::ir::{
    ArbiterSpec,
    AccessNeeded, BoundExpr, BoundInsert, BoundQuery, BoundSelect, BoundStatement, DistinctSpec, ExprKind, FromItem,
    GroupBy, InsertSource, OutputColumn, Overriding, QueryBody, RangeColumn, RangeEntry, RangeKind, TargetColumn,
    TargetEntry, TargetTable, ConflictAction, WcoKind, BoundValues, WrittenInsert,
};
use pgarbor_catalog::model::RelKind;
use pgarbor_types::{registry, TypeId};

/// SQLSTATE 428C9 (`GENERATED_ALWAYS`): a non-DEFAULT value for an identity ALWAYS or generated column.
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");

/// Bind an INSERT statement (module docs).
pub fn bind_insert(b: &mut Binder, ins: &Insert) -> Result<BoundStatement> {
    reject_foreign_syntax(b, ins)?;
    b.scopes.push(QueryScope::new(ScopeKind::Insert));
    let bound = bind_insert_in_scope(b, ins);
    let scope = b.scopes.pop();
    let mut bound = bound?;
    let scope = scope.ok_or_else(|| PgError::internal("binder: INSERT scope missing"))?;
    bound.range_table = scope.range_table;
    if b.storing_definition {
        return Ok(BoundStatement::Insert(Box::new(bound)));
    }
    let env = b.env;
    if bound.target.kind == pgarbor_catalog::model::RelKind::View {
        let by_rule = env.snapshot().relation(bound.target.oid).is_some_and(|r| super::rule_rewrite::takes_view_as_written(b, r, DmlKind::Insert));
        if !by_rule {
            super::view_dml::rewrite_insert(b, &mut bound)?;
        } else if b.plain_view != Some(bound.target.oid)
            && bound.on_conflict.as_ref().is_some_and(|c| matches!(c.arbiter.spec, ArbiterSpec::Inferred { .. }))
        {
            // The view stays the target, and a view has no index to arbitrate with. PG's rewriter refuses
            // ON CONFLICT under the view's own rules before the planner looks for an arbiter.
            let refused = env.snapshot().relation(bound.target.oid).is_some_and(|r| super::rule_rewrite::rules_refuse_on_conflict(r, env.replica_role()));
            return Err(if refused { super::rule_rewrite::on_conflict_over_rules() } else { on_conflict::no_arbiter_error() });
        }
    }
    target_table::require_reads(&mut bound.target, bound.range_table.first());
    if let Some(rel) = env.snapshot().relation(bound.target.oid) {
        // PG requires SELECT on the target once ON CONFLICT names an arbiter, so the proposed row
        // must then pass the SELECT policies too.
        let do_update = bound.on_conflict.as_ref().is_some_and(|c| matches!(c.action, ConflictAction::DoUpdate { .. }));
        let reads = do_update || bound.range_table.first().is_some_and(|e| e.access.select);
        let wco = b.with_check_as(bound.target.check_as, |b| {
            let mut wco = super::rls::target_wcos(b, rel, super::rls::RlsCmd::Insert, reads)?;
            if do_update {
                let cmd = super::rls::RlsCmd::Update;
                wco.extend(super::rls::existing_row_checks(b, rel, cmd, WcoKind::RlsConflict, true)?);
                wco.extend(super::rls::target_wcos(b, rel, cmd, true)?);
            }
            Ok(wco)
        })?;
        bound.target.wco.splice(0..0, wco);
    }
    Ok(BoundStatement::Insert(Box::new(bound)))
}

/// Options that sqlparser accepts but PostgreSQL does not have (SQLite, MySQL, Hive, multi-table
/// forms). PostgreSQL reports these as a syntax error at the foreign keyword.
fn reject_foreign_syntax(b: &Binder, ins: &Insert) -> Result<()> {
    let bad = |word: &str| -> Result<()> { Err(diag::syntax_error_near(word, b.pos(ins))) };
    if ins.or.is_some() {
        return bad("OR");
    }
    if ins.ignore {
        return bad("IGNORE");
    }
    if ins.overwrite {
        return bad("OVERWRITE");
    }
    if ins.replace_into {
        return bad("REPLACE");
    }
    if ins.partitioned.is_some() {
        return bad("PARTITION");
    }
    if let Some(first) = ins.after_columns.first() {
        return bad(first.value.as_str());
    }
    if ins.priority.is_some() {
        return bad("PRIORITY");
    }
    if ins.insert_alias.is_some() {
        return bad("AS");
    }
    if ins.output.is_some() {
        return bad("OUTPUT");
    }
    if ins.settings.is_some() {
        return bad("SETTINGS");
    }
    if ins.format_clause.is_some() {
        return bad("FORMAT");
    }
    if !ins.optimizer_hints.is_empty() {
        return bad("/*+");
    }
    if ins.has_table_keyword {
        return bad("TABLE");
    }
    if !ins.assignments.is_empty() {
        return bad("SET");
    }
    if ins.multi_table_insert_type.is_some()
        || !ins.multi_table_into_clauses.is_empty()
        || !ins.multi_table_when_clauses.is_empty()
        || ins.multi_table_else_clause.is_some()
    {
        return bad("ALL");
    }
    if !ins.into {
        let word = match &ins.table {
            TableObject::TableName(name) => name.to_string(),
            _ => String::new(),
        };
        return bad(word.as_str());
    }
    if !matches!(ins.table, TableObject::TableName(_)) {
        return bad("(");
    }
    if let Some(OnInsert::DuplicateKeyUpdate(_)) = &ins.on {
        return bad("DUPLICATE");
    }
    Ok(())
}

/// Body of INSERT, run with the INSERT scope already pushed. The caller takes the range table.
fn bind_insert_in_scope(b: &mut Binder, ins: &Insert) -> Result<BoundInsert> {
    let name: &ObjectName = match &ins.table {
        TableObject::TableName(name) => name,
        _ => return Err(diag::syntax_error_near("(", b.pos(ins))),
    };
    let alias = ins.table_alias.as_ref().map(|a| &a.alias);
    let (target, target_rt) = target_table::open_target_table(b, name, alias, DmlKind::Insert, true)?;

    // Explicit column list (attnum, position of the name), or None for the implicit list.
    let explicit: Option<Vec<InsertCol>> = if ins.columns.is_empty() {
        None
    } else {
        Some(resolve_column_list(b, &ins.columns, &target)?)
    };
    // sqlparser 0.63 has no OVERRIDING clause in its `Insert` node; the parser strips it and passes it here.
    let at = ins.insert_token.0.span.start;
    let overriding: Option<Overriding> = match b.cte_overriding.iter().find(|(head, _)| *head == at) {
        Some((_, overriding)) => Some(*overriding),
        None => b.overriding.take(),
    };

    let mut written_rows = Vec::new();
    let (source, columns, source_coercion) = match ins.source.as_deref() {
        None => {
            if explicit.is_some() {
                return Err(diag::syntax_error_near("DEFAULT", b.pos(ins)));
            }
            (InsertSource::DefaultValues, Vec::new(), false)
        }
        Some(query) => {
            let implicit_cols: Vec<InsertCol>;
            let cols: &[InsertCol] = match &explicit {
                Some(list) => list.as_slice(),
                None => {
                    implicit_cols = target.live_columns().map(|c| InsertCol::whole(c.attnum)).collect();
                    implicit_cols.as_slice()
                }
            };
            bind_source(b, query, &target, target_rt, cols, explicit.is_some(), overriding, &mut written_rows)?
        }
    };

    let written = explicit.as_ref().filter(|list| list.iter().any(|e| !e.path.is_empty())).map(|list| {
        Box::new(WrittenInsert { targets: list.iter().map(InsertCol::written).collect(), rows: written_rows })
    });

    // The target is visible again for ON CONFLICT and RETURNING (the source hid it).
    set_entry_visible(b, target_rt, true)?;
    mark_insert_columns(b, target_rt, &columns)?;

    let on_conflict = match &ins.on {
        Some(OnInsert::OnConflict(oc)) => Some(on_conflict::bind_on_conflict(b, oc, &target, &columns)?),
        _ => None,
    };
    if let Some(bound_oc) = &on_conflict {
        on_conflict::mark_reads(b, bound_oc, target_rt)?;
        if bound_oc.excluded_rt != 0 {
            // `excluded` is visible in ON CONFLICT only, not in RETURNING (PG drops it from the
            // namespace after transformOnConflictClause): hide the entry and its namespace item.
            set_entry_visible(b, bound_oc.excluded_rt, false)?;
            let excluded_rt = bound_oc.excluded_rt;
            for item in b.scope_mut()?.namespace.iter_mut().filter(|ns| ns.rt_index == Some(excluded_rt)) {
                item.rel_visible = false;
                item.cols_visible = false;
            }
        }
    }

    let returning = bind_returning(b, ins.returning.as_deref(), target_rt)?;

    Ok(BoundInsert {
        target,
        range_table: Vec::new(),
        ctes: Vec::new(),
        columns,
        source,
        source_coercion,
        overriding,
        on_conflict,
        returning: returning.items,
        old_rt: returning.old_rt,
        new_rt: returning.new_rt,
        written,
    })
}

/// Explicit INSERT column list (PG `checkInsertTargets`): each entry names a live column (42703). A
/// whole column may be named once and not together with a part of it (42701); parts of one column may
/// repeat. An entry with subscripts or fields is bound by `insert_target`.
pub(super) fn resolve_column_list(b: &mut Binder, names: &[ObjectName], target: &TargetTable) -> Result<Vec<InsertCol>> {
    let mut out: Vec<InsertCol> = Vec::with_capacity(names.len());
    for obj in names {
        let entry = insert_target::bind_entry(b, target, obj)?;
        if let Some(prev) = out.iter().find(|p| p.attnum == entry.attnum) {
            if prev.path.is_empty() || entry.path.is_empty() {
                let name = col_of(target, entry.attnum)?.name.clone();
                return Err(diag::column_specified_twice(&name, entry.pos));
            }
        }
        out.push(entry);
    }
    Ok(out)
}

/// Implicit column list: all live columns in attnum order, generated ones included (PG
/// `checkInsertTargets`); `insert into g values (1)` works because fewer expressions than columns
/// fill only the leading ones, and `values (1, DEFAULT)` addresses the generated column.
pub(super) fn implicit_column_list(target: &TargetTable) -> Vec<i16> {
    target.live_columns().map(|c| c.attnum).collect()
}

/// Bind the row source. Returns the source and the target attnums it fills, in source order.
/// With an implicit column list and fewer expressions than columns, only the leading columns are
/// filled and the rest take their defaults (PG `transformInsertRow` allows this without a list).
#[allow(clippy::too_many_arguments)]
fn bind_source(
    b: &mut Binder,
    query: &Query,
    target: &TargetTable,
    target_rt: u32,
    cols: &[InsertCol],
    explicit: bool,
    overriding: Option<Overriding>,
    written_rows: &mut Vec<Vec<BoundExpr>>,
) -> Result<(InsertSource, Vec<i16>, bool)> {
    let plain = query.with.is_none()
        && query.order_by.is_none()
        && query.limit_clause.is_none()
        && query.fetch.is_none()
        && query.locks.is_empty();
    if let (true, SetExpr::Values(vals)) = (plain, &*query.body) {
        // PG: the target relation is not in the namespace of the VALUES expressions.
        let mut first_saved: Option<(usize, bool, bool)> = None;
        let mut extra_saved: Vec<(usize, bool, bool)> = Vec::new();
        for (i, ns) in b.scope_mut()?.namespace.iter_mut().enumerate() {
            if ns.rt_index == Some(target_rt) {
                let entry = (i, ns.rel_visible, ns.cols_visible);
                if first_saved.is_none() {
                    first_saved = Some(entry);
                } else {
                    extra_saved.push(entry);
                }
                ns.rel_visible = false;
                ns.cols_visible = false;
            }
        }
        let r = expand_values_stars(b, vals).and_then(|expanded| {
            bind_values_source(b, expanded.as_ref().unwrap_or(vals), target, cols, explicit, overriding, written_rows)
        });
        if let Some((i, rv, cv)) = first_saved {
            if let Some(ns) = b.scope_mut()?.namespace.get_mut(i) {
                ns.rel_visible = rv;
                ns.cols_visible = cv;
            }
        }
        for (i, rv, cv) in extra_saved {
            if let Some(ns) = b.scope_mut()?.namespace.get_mut(i) {
                ns.rel_visible = rv;
                ns.cols_visible = cv;
            }
        }
        return r.map(|(source, columns)| (source, columns, false));
    }
    bind_query_source(b, query, target, target_rt, cols, explicit, overriding)
}

/// PG `transformExpressionList`: `t.*` in a VALUES row stands for the columns of `t` (so `new.*` in a
/// rule action is a list, not a whole-row value). `None` when no row has such a cell.
fn expand_values_stars(b: &mut Binder, vals: &Values) -> Result<Option<Values>> {
    if !vals.rows.iter().any(|row| row.content.iter().any(|e| matches!(e, Expr::QualifiedWildcard(..)))) {
        return Ok(None);
    }
    let mut out = vals.clone();
    for row in &mut out.rows {
        let mut cells = Vec::with_capacity(row.content.len());
        for cell in std::mem::take(&mut row.content) {
            let Expr::QualifiedWildcard(name, _) = &cell else {
                cells.push(cell);
                continue;
            };
            let qualifier = b.qual(name)?;
            // A PL/pgSQL record is no range entry; `values::expand_cell` expands it.
            if super::scope::find_rel_item(b, qualifier.schema_str(), &qualifier.name, qualifier.pos)?.is_none() {
                cells.push(cell);
                continue;
            }
            let written: Vec<Ident> = name.0.iter().filter_map(|part| part.as_ident().cloned()).collect();
            let span = written.first().map_or_else(Span::empty, |id| id.span);
            for (column, _) in super::scope::expand_star(b, Some(&qualifier), qualifier.pos)? {
                let mut path = written.clone();
                let mut field = Ident::with_quote('"', column);
                field.span = span;
                path.push(field);
                cells.push(Expr::CompoundIdentifier(path));
            }
        }
        row.content = cells;
    }
    Ok(Some(out))
}

/// VALUES source: cells are assignment-coerced by `values::bind_values_body` (indirected entries with
/// the part's type); here the identity and generated rules are applied per cell, and the cells of
/// one target column fold into one value (`insert_target::fold`). Where folding would reorder the
/// cells of several rows, the source is built by [`evaluate_then_fold`] instead.
fn bind_values_source(
    b: &mut Binder,
    vals: &Values,
    target: &TargetTable,
    cols: &[InsertCol],
    explicit: bool,
    overriding: Option<Overriding>,
    written_rows: &mut Vec<Vec<BoundExpr>>,
) -> Result<(InsertSource, Vec<i16>)> {
    let row_len = match vals.rows.first() {
        Some(row) => values::row_width(b, &row.content)?,
        None => cols.len(),
    };
    let used: &[InsertCol] = if !explicit && row_len < cols.len() { &cols[..row_len] } else { cols };
    let has_indirection = used.iter().any(|e| !e.path.is_empty());
    let attnums = if has_indirection {
        insert_target::distinct_attnums(used)
    } else {
        used.iter().map(|e| e.attnum).collect()
    };
    let mut targets: Vec<InsertTargetCol> = Vec::with_capacity(used.len());
    for entry in used {
        let col = col_of(target, entry.attnum)?;
        targets.push(InsertTargetCol {
            attnum: entry.attnum,
            name: col.name.clone(),
            ty: entry.value_ty(col.ty),
            pos: entry.pos,
            indirect: entry.indirect(),
        });
    }
    let mut bound = values::bind_values_body(b, vals, Some(targets.as_slice()))?;
    if !has_indirection {
        let mut any_special = false;
        for entry in used {
            let col = col_of(target, entry.attnum)?;
            if col.identity.is_some() || col.generated.is_some() {
                any_special = true;
                break;
            }
        }
        if any_special {
            enum ColFate<'a> {
                Keep,
                UseDefault(i16, TypeId),
                Reject(&'a TargetColumn),
            }
            let mut fates: Vec<ColFate<'_>> = Vec::with_capacity(used.len());
            for entry in used {
                let col = col_of(target, entry.attnum)?;
                let fate = if col.identity.is_none() && col.generated.is_none() {
                    ColFate::Keep
                } else {
                    match supplied_fate(col, overriding) {
                        Ok(SuppliedFate::Keep) => ColFate::Keep,
                        Ok(SuppliedFate::UseDefault) => ColFate::UseDefault(entry.attnum, col.ty),
                        Err(_) => ColFate::Reject(col),
                    }
                };
                fates.push(fate);
            }
            for row in &mut bound.rows {
                for (cell, fate) in row.iter_mut().zip(fates.iter()) {
                    if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
                        continue;
                    }
                    match *fate {
                        ColFate::Keep => {}
                        ColFate::UseDefault(attnum, ty) => {
                            *cell = BoundExpr::new(ExprKind::SetToDefault { attnum }, ty);
                        }
                        ColFate::Reject(col) => {
                            supplied_fate(col, overriding)?;
                        }
                    }
                }
            }
        }
        let srf_row = bound.rows.len() == 1 && bound.rows[0].iter().any(BoundExpr::contains_srf);
        if srf_row {
            match evaluate_then_fold(b, target, used, &bound.rows, overriding, true)? {
                Some(source) => return Ok(source),
                None => {
                    return Err(PgError::unimplemented(
                        "SQL-26",
                        "set-returning function in INSERT ... VALUES for a view without column defaults",
                    ))
                }
            }
        }
        return Ok((InsertSource::Values(bound.rows), attnums));
    }
    let mut slots: Vec<Vec<BoundExpr>> = Vec::with_capacity(bound.rows.len());
    for row in bound.rows {
        let mut cells: Vec<BoundExpr> = Vec::with_capacity(row.len());
        for (cell, entry) in row.into_iter().zip(used.iter()) {
            cells.push(bind_entry_cell(target, entry, cell, overriding)?);
        }
        written_rows.push(cells.clone());
        slots.push(cells);
    }
    // A single row with a set-returning function is a target list (PG `EXPR_KIND_VALUES_SINGLE`
    // plans it as a SELECT), so it takes the query path below. Several rows that interleave their
    // columns evaluate their expressions one column at a time (PG plans them as a target list too).
    let srf_row = slots.len() == 1 && slots[0].iter().any(BoundExpr::contains_srf);
    if srf_row || (slots.len() > 1 && parts_interleaved(used)) {
        match evaluate_then_fold(b, target, used, &slots, overriding, srf_row)? {
            Some(source) => return Ok(source),
            None if srf_row => {
                return Err(PgError::unimplemented(
                    "SQL-26",
                    "set-returning function in INSERT ... VALUES for a view without column defaults",
                ))
            }
            None => {}
        }
    }
    let mut rows: Vec<Vec<BoundExpr>> = Vec::with_capacity(slots.len());
    for cells in &slots {
        rows.push(fold_cells(b, target, used, &attnums, cells)?);
    }
    Ok((InsertSource::Values(rows), attnums))
}

/// Whether another column is named between two parts of one column, as in `(a[1], b, a[2])`.
fn parts_interleaved(used: &[InsertCol]) -> bool {
    used.iter().enumerate().any(|(i, entry)| {
        used[..i].iter().rposition(|p| p.attnum == entry.attnum).is_some_and(|prev| prev + 1 != i)
    })
}

/// VALUES lists as a derived table with one output per entry, under the folding projection: every
/// row's cells are then evaluated in list order before its columns are assembled (PG plans the
/// lists as a VALUES range table entry). `None` when a DEFAULT cell is left to the view rewriter.
fn evaluate_then_fold(
    b: &mut Binder,
    target: &TargetTable,
    used: &[InsertCol],
    slots: &[Vec<BoundExpr>],
    overriding: Option<Overriding>,
    as_select: bool,
) -> Result<Option<(InsertSource, Vec<i16>)>> {
    // Columns the write computes itself (their cells can only mean DEFAULT) stay out of the source.
    let mut kept: Vec<usize> = Vec::with_capacity(used.len());
    for (i, entry) in used.iter().enumerate() {
        let col = col_of(target, entry.attnum)?;
        let computed = col.generated.is_some()
            || match col.identity {
                Some(IdentityKind::Always) => overriding != Some(Overriding::System),
                Some(IdentityKind::ByDefault) => overriding == Some(Overriding::User),
                None => false,
            };
        if !computed {
            kept.push(i);
        }
    }
    let mut rows: Vec<Vec<BoundExpr>> = Vec::with_capacity(slots.len());
    for cells in slots {
        let mut row = Vec::with_capacity(kept.len());
        for &i in &kept {
            let mut cell = cells[i].clone();
            if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
                let col = col_of(target, used[i].attnum)?;
                cell = match &col.default {
                    Some(default) => default.clone(),
                    None if target.kind == RelKind::View => return Ok(None),
                    // A domain still checks the NULL.
                    None => {
                        let base = TypeId::of(registry::base_type(b.env, col.ty.oid));
                        coerce::coerce_assignment(b, &BoundArg::new(BoundExpr::null(base), None), &col.name, col.ty)?
                    }
                };
            }
            // Two levels down: under the projection, inside its derived table.
            row.push(rule_rewrite::deepen(cell, 2)?);
        }
        rows.push(row);
    }
    let types: Vec<TypeId> = rows.first().map(|r| r.iter().map(|c| c.ty).collect()).unwrap_or_default();
    let output = types.iter().map(|ty| OutputColumn { name: "column".into(), ty: *ty, origin: None }).collect();
    let body = if as_select {
        let mut sel = BoundSelect::empty();
        sel.has_target_srfs = rows.iter().flatten().any(BoundExpr::contains_srf);
        sel.target_list = rows
            .into_iter()
            .flatten()
            .map(|expr| TargetEntry { expr, name: "column".into(), junk: false, origin: None })
            .collect();
        QueryBody::Select(Box::new(sel))
    } else {
        QueryBody::Values(BoundValues { rows, types })
    };
    let inner = rule_rewrite::query_of(body, output);
    let entries: Vec<InsertCol> = kept.iter().map(|&i| used[i].clone()).collect();
    let attnums = insert_target::distinct_attnums(&entries);
    let q = coercing_projection(b, inner, target, &entries, &attnums, &vec![None; entries.len()])?;
    Ok(Some((InsertSource::Query(Box::new(q)), attnums)))
}

/// One source cell of an entry. A whole column takes the usual identity and generated rules; a part
/// of a column cannot be DEFAULT (PG `transformAssignedExpr`).
pub(super) fn bind_entry_cell(target: &TargetTable, entry: &InsertCol, cell: BoundExpr, overriding: Option<Overriding>) -> Result<BoundExpr> {
    if entry.path.is_empty() {
        return bind_value_cell(target, entry.attnum, cell, overriding);
    }
    if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
        return Err(insert_target::default_error(entry));
    }
    let bound = bind_value_cell(target, entry.attnum, cell, overriding)?;
    if matches!(bound.kind, ExprKind::SetToDefault { .. }) {
        return Err(PgError::unimplemented("SQL-28", "subscript or field assignment with OVERRIDING USER VALUE"));
    }
    Ok(bound)
}

/// The cells of one row, one per distinct target column: the indirected entries of a column fold into
/// one value; a whole column keeps its cell.
pub(super) fn fold_cells(
    b: &mut Binder,
    target: &TargetTable,
    used: &[InsertCol],
    attnums: &[i16],
    cells: &[BoundExpr],
) -> Result<Vec<BoundExpr>> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(attnums.len());
    for &attnum in attnums {
        let col = col_of(target, attnum)?;
        let group: Vec<usize> = (0..used.len()).filter(|&i| used[i].attnum == attnum).collect();
        if let [i] = group.as_slice() {
            if used[*i].path.is_empty() {
                out.push(cells[*i].clone());
                continue;
            }
        }
        let parts: Vec<(&InsertCol, BoundExpr)> = group.iter().map(|&i| (&used[i], cells[i].clone())).collect();
        out.push(insert_target::fold(b, col, parts)?);
    }
    Ok(out)
}

/// Query source (`INSERT .. SELECT`, VALUES with extra clauses): the target is hidden from the
/// sub-select; unknown literal outputs take the entry's type; other type differences are bridged by
/// a coercing projection, which also folds indirected entries into their columns.
fn bind_query_source(
    b: &mut Binder,
    query: &Query,
    target: &TargetTable,
    target_rt: u32,
    cols: &[InsertCol],
    explicit: bool,
    overriding: Option<Overriding>,
) -> Result<(InsertSource, Vec<i16>, bool)> {
    set_entry_visible(b, target_rt, false)?;
    // PG adds the target to the namespace only after binding the source, so the source cannot see
    // its columns even as outer references.
    let namespace = std::mem::take(&mut b.scope_mut()?.namespace);
    let qctx = QueryCtx { keep_unknown_outputs: true, ..QueryCtx::default() };
    let bound = select::bind_query(b, query, &qctx);
    b.scope_mut()?.namespace = namespace;
    set_entry_visible(b, target_rt, true)?;
    let mut q: BoundQuery = bound?;

    let width = q.width();
    if width > cols.len() {
        return Err(diag::insert_too_many_expressions(None));
    }
    if width < cols.len() && explicit {
        return Err(diag::insert_too_many_columns(cols[width].pos));
    }
    let used: &[InsertCol] = &cols[..width];
    let attnums = insert_target::distinct_attnums(used);
    // Source positions of the output columns, for errors raised by the per-column coercions.
    let positions = setop::column_positions(b, &*query.body, width);
    for entry in used {
        // Query rows cannot say DEFAULT: identity ALWAYS / generated columns are errors unless
        // overridden (with OVERRIDING USER VALUE the executor ignores the supplied value).
        let col = col_of(target, entry.attnum)?;
        let fate = supplied_fate(col, overriding)?;
        if matches!(fate, SuppliedFate::UseDefault) && !entry.path.is_empty() {
            return Err(PgError::unimplemented("SQL-28", "subscript or field assignment with OVERRIDING USER VALUE"));
        }
    }

    {
        let BoundQuery { body, output, .. } = &mut q;
        if let QueryBody::Select(sel) = body {
            let mut k: usize = 0;
            for te in sel.target_list.iter_mut() {
                if te.junk {
                    continue;
                }
                let Some(entry) = used.get(k) else { break };
                if te.expr.ty.oid == pgarbor_types::oids::UNKNOWN {
                    let col = col_of(target, entry.attnum)?;
                    let arg = BoundArg::new(te.expr.clone(), positions.get(k).copied().flatten());
                    te.expr = coerce::coerce_assignment(b, &arg, &col.name, entry.value_ty(col.ty))?;
                    if let Some(o) = output.get_mut(k) {
                        o.ty = te.expr.ty;
                    }
                }
                k += 1;
            }
        }
    }

    let mut needs_wrap = used.iter().any(|e| !e.path.is_empty());
    for (i, entry) in used.iter().enumerate() {
        if !entry.path.is_empty() {
            continue;
        }
        let col = col_of(target, entry.attnum)?;
        if q.output.get(i).map(|o| o.ty) != Some(col.ty) {
            needs_wrap = true;
        }
    }
    let q = if needs_wrap { coercing_projection(b, q, target, used, &attnums, &positions)? } else { q };
    Ok((InsertSource::Query(Box::new(q)), attnums, needs_wrap))
}

/// Projection over a query source with one output per target column (`attnums`). Each source output
/// is coerced to its entry's type and the entries of one column fold into its value.
fn coercing_projection(
    b: &mut Binder,
    inner: BoundQuery,
    target: &TargetTable,
    used: &[InsertCol],
    attnums: &[i16],
    positions: &[Option<u32>],
) -> Result<BoundQuery> {
    let mut range_columns: Vec<RangeColumn> = Vec::with_capacity(inner.output.len());
    for o in &inner.output {
        range_columns.push(RangeColumn { name: o.name.clone(), ty: o.ty, dropped: false, mark: Default::default() });
    }
    let mut target_list: Vec<TargetEntry> = Vec::with_capacity(attnums.len());
    let mut output: Vec<OutputColumn> = Vec::with_capacity(attnums.len());
    for &attnum in attnums {
        let col = col_of(target, attnum)?;
        let group: Vec<usize> = (0..used.len()).filter(|&i| used[i].attnum == attnum).collect();
        let mut parts: Vec<(&InsertCol, BoundExpr)> = Vec::with_capacity(group.len());
        for &i in &group {
            let entry = &used[i];
            let src_out = inner.output.get(i).ok_or_else(|| PgError::internal("INSERT: projection width mismatch"))?;
            let src = BoundExpr::column(0, 1, (i + 1) as i16, src_out.ty);
            let value_ty = entry.value_ty(col.ty);
            let expr = if src_out.ty == value_ty {
                src
            } else {
                let arg = BoundArg::new(src, positions.get(i).copied().flatten());
                match entry.indirect() {
                    None => coerce::coerce_assignment(b, &arg, &col.name, col.ty)?,
                    Some(kind) => insert_target::coerce_indirect(b, &arg, &col.name, value_ty, &kind)?,
                }
            };
            parts.push((entry, expr));
        }
        let first = *group.first().ok_or_else(|| PgError::internal("INSERT: column without a source"))?;
        let name = inner.output.get(first).ok_or_else(|| PgError::internal("INSERT: projection width mismatch"))?.name.clone();
        let expr = insert_target::fold(b, col, parts)?;
        output.push(OutputColumn { name: name.clone(), ty: expr.ty, origin: None });
        target_list.push(TargetEntry { expr, name, junk: false, origin: None });
    }
    let entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(inner) },
        alias: crate::ir::COERCED_SOURCE_ALIAS.to_string(),
        columns: range_columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    let sel = BoundSelect {
        range_table: vec![entry],
        from: vec![FromItem::Range(1)],
        where_: None,
        target_list,
        group_by: GroupBy::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: false,
        has_windows: false,
        has_target_srfs: false,
        has_sublinks: false,
    };
    Ok(BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    })
}

/// What a supplied (non-DEFAULT) value means for a column.
enum SuppliedFate {
    /// The value is stored as given.
    Keep,
    /// The value is ignored and the column default is used (OVERRIDING USER VALUE on an identity).
    UseDefault,
}

/// PG `rewriteTargetListIU` rules for a non-DEFAULT value.
fn supplied_fate(col: &TargetColumn, overriding: Option<Overriding>) -> Result<SuppliedFate> {
    if matches!(col.identity, Some(IdentityKind::Always)) {
        return match overriding {
            Some(Overriding::System) => Ok(SuppliedFate::Keep),
            Some(Overriding::User) => Ok(SuppliedFate::UseDefault),
            None => Err(identity_always_error(&col.name)),
        };
    }
    if col.generated.is_some() {
        return Err(generated_column_error(&col.name));
    }
    Ok(SuppliedFate::Keep)
}

/// Apply [`supplied_fate`] to one bound VALUES cell.
pub(super) fn bind_value_cell(target: &TargetTable, attnum: i16, cell: BoundExpr, overriding: Option<Overriding>) -> Result<BoundExpr> {
    if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
        return Ok(cell);
    }
    let col = col_of(target, attnum)?;
    match supplied_fate(col, overriding)? {
        SuppliedFate::Keep => Ok(cell),
        SuppliedFate::UseDefault => Ok(BoundExpr::new(ExprKind::SetToDefault { attnum }, col.ty)),
    }
}

fn identity_always_error(name: &str) -> PgError {
    PgError::new(GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{name}\""))
        .with_detail(format!("Column \"{name}\" is an identity column defined as GENERATED ALWAYS."))
        .with_hint("Use OVERRIDING SYSTEM VALUE to override.")
}

fn generated_column_error(name: &str) -> PgError {
    PgError::new(GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{name}\""))
        .with_detail(format!("Column \"{name}\" is a generated column."))
}

pub(super) fn col_of(target: &TargetTable, attnum: i16) -> Result<&TargetColumn> {
    target.column(attnum).ok_or_else(|| PgError::internal(format!("INSERT: no target column with attnum {attnum}")))
}

/// Range-table index (1-based) to vector index.
fn range_index(rt: u32) -> Result<usize> {
    (rt as usize).checked_sub(1).ok_or_else(|| PgError::internal("INSERT: range-table index 0"))
}

pub(super) fn set_entry_visible(b: &mut Binder, rt: u32, visible: bool) -> Result<()> {
    let idx = range_index(rt)?;
    let scope = b.scope_mut()?;
    match scope.range_table.get_mut(idx) {
        Some(entry) => {
            entry.visible = visible;
            Ok(())
        }
        None => Err(PgError::internal(format!("INSERT: no range-table entry {rt}"))),
    }
}

pub(super) fn mark_insert_columns(b: &mut Binder, target_rt: u32, columns: &[i16]) -> Result<()> {
    let idx = range_index(target_rt)?;
    let scope = b.scope_mut()?;
    let entry = scope.range_table.get_mut(idx).ok_or_else(|| PgError::internal("INSERT: missing target entry"))?;
    for &attnum in columns {
        mark_access(&mut entry.access, AccessKind::Insert, attnum);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::GeneratedKind;
    use pgarbor_types::TypeId;

    fn column(attnum: i16, name: &str, identity: Option<IdentityKind>, generated: bool) -> TargetColumn {
        TargetColumn {
            attnum,
            name: name.to_string(),
            ty: TypeId::INT4,
            dropped: false,
            not_null: false,
            collation: 0,
            default: None,
            identity,
            generated: if generated {
                Some((GeneratedKind::Stored, BoundExpr::bool_const(true)))
            } else {
                None
            },
        }
    }

    fn table(columns: Vec<TargetColumn>) -> TargetTable {
        TargetTable {
            oid: 16384,
            namespace: 2200,
            schema: "public".to_string(),
            name: "t".to_string(),
            kind: pgarbor_catalog::model::RelKind::Table,
            columns,
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        }
    }

    #[test]
    fn identity_always_error_text() {
        let e = identity_always_error("id");
        assert_eq!(e.sqlstate.code(), "428C9");
        assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"id\"");
        assert_eq!(e.detail.as_deref(), Some("Column \"id\" is an identity column defined as GENERATED ALWAYS."));
        assert_eq!(e.hint.as_deref(), Some("Use OVERRIDING SYSTEM VALUE to override."));
    }

    #[test]
    fn generated_column_error_text() {
        let e = generated_column_error("g");
        assert_eq!(e.sqlstate.code(), "428C9");
        assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"g\"");
        assert_eq!(e.detail.as_deref(), Some("Column \"g\" is a generated column."));
        assert!(e.hint.is_none());
    }

    #[test]
    fn supplied_fate_rules() {
        let always = column(1, "id", Some(IdentityKind::Always), false);
        assert!(supplied_fate(&always, None).is_err());
        assert!(matches!(supplied_fate(&always, Some(Overriding::System)), Ok(SuppliedFate::Keep)));
        assert!(matches!(supplied_fate(&always, Some(Overriding::User)), Ok(SuppliedFate::UseDefault)));
        let generated = column(2, "g", None, true);
        assert!(supplied_fate(&generated, Some(Overriding::System)).is_err());
        let plain = column(3, "v", None, false);
        assert!(matches!(supplied_fate(&plain, None), Ok(SuppliedFate::Keep)));
    }

    #[test]
    fn implicit_list_includes_generated_columns() {
        let t = table(vec![
            column(1, "a", None, false),
            column(2, "b", None, true),
            column(3, "c", Some(IdentityKind::ByDefault), false),
        ]);
        assert_eq!(implicit_column_list(&t), vec![1, 2, 3]);
    }

    #[test]
    fn default_cell_for_overridden_identity() {
        let t = table(vec![column(1, "id", Some(IdentityKind::Always), false)]);
        let cell = BoundExpr::constant(pgarbor_types::Datum::Null, TypeId::INT4);
        let out = bind_value_cell(&t, 1, cell, Some(Overriding::User)).ok();
        assert_eq!(out.map(|e| e.kind), Some(ExprKind::SetToDefault { attnum: 1 }));
    }
}
