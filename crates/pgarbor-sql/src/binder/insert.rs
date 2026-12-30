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
//!
//!    For a query source the check applies to the column list (columns named in the list that are
//!    GENERATED ALWAYS identity or generated: same 428C9 error unless overriding).
//! 5. `ON CONFLICT`: `on_conflict::bind_on_conflict` (needs the target and column list).
//! 6. `RETURNING`: `returning::bind_returning` (columns of the target, plus `excluded` is NOT visible).
//! 7. Pop the scope; result `BoundStatement::Insert(Box<BoundInsert { target, range_table, ctes,
//!    columns, source, overriding, on_conflict, returning }>)`. `WITH` on the INSERT (`ins.source`'s
//!    own `with`, or the statement-level WITH in sqlparser's `Query` wrapping): `cte::bind_with` with
//!    `top_level = true`; the CTEs go to `BoundInsert::ctes`.
//!
//! Privileges: `access.insert_cols` = target columns written; `select` for ON CONFLICT/RETURNING refs.
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{Expr, Ident, Insert, ObjectName, OnInsert, Query, SetExpr, TableObject, Values};
use sqlparser::tokenizer::Span;

use super::context::Binder;
use super::on_conflict;
use super::scope::{QueryScope, ScopeKind};
use super::target_table::{self, DmlKind};
use super::insert_target::{self, InsertCol};
use super::returning::bind_returning;
use super::values::{self, InsertTargetCol};
use crate::diag;
use crate::ir::{
    ArbiterSpec, BoundExpr, BoundInsert, BoundStatement, ConflictAction, ExprKind, InsertSource, Overriding,
    TargetColumn, TargetTable, WcoKind, WrittenInsert,
};
use pgarbor_types::TypeId;

#[cfg(test)]
use crate::ir::{QueryBody, RangeKind};
#[cfg(test)]
use pgarbor_catalog::model::{IdentityKind, RelKind};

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
            let dst = InsertTargets { target: &target, target_rt, cols, explicit: explicit.is_some(), overriding };
            bind_source(b, query, dst, &mut written_rows)?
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
        if let Some(prev) = out.iter().find(|p| p.attnum == entry.attnum)
            && (prev.path.is_empty() || entry.path.is_empty()) {
                let name = col_of(target, entry.attnum)?.name.clone();
                return Err(diag::column_specified_twice(&name, entry.pos));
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

struct InsertTargets<'a> {
    target: &'a TargetTable,
    target_rt: u32,
    cols: &'a [InsertCol],
    explicit: bool,
    overriding: Option<Overriding>,
}

/// Bind the row source. Returns the source and the target attnums it fills, in source order.
/// With an implicit column list and fewer expressions than columns, only the leading columns are
/// filled and the rest take their defaults (PG `transformInsertRow` allows this without a list).
fn bind_source(
    b: &mut Binder,
    query: &Query,
    dst: InsertTargets<'_>,
    written_rows: &mut Vec<Vec<BoundExpr>>,
) -> Result<(InsertSource, Vec<i16>, bool)> {
    let InsertTargets { target, target_rt, cols, explicit, overriding } = dst;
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
        if let Some((i, rv, cv)) = first_saved
            && let Some(ns) = b.scope_mut()?.namespace.get_mut(i) {
                ns.rel_visible = rv;
                ns.cols_visible = cv;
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
            return evaluate_then_fold(b, target, used, &bound.rows, overriding, true);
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
        return evaluate_then_fold(b, target, used, &slots, overriding, srf_row);
    }
    let mut rows: Vec<Vec<BoundExpr>> = Vec::with_capacity(slots.len());
    for cells in &slots {
        rows.push(fold_cells(b, target, used, &attnums, cells)?);
    }
    Ok((InsertSource::Values(rows), attnums))
}

#[path = "insert_source.rs"]
mod insert_source;

pub(super) use insert_source::{bind_entry_cell, bind_value_cell, col_of, fold_cells, mark_insert_columns, set_entry_visible};
use insert_source::{bind_query_source, evaluate_then_fold, parts_interleaved, supplied_fate, SuppliedFate};
#[cfg(test)]
use insert_source::{generated_column_error, identity_always_error};

#[cfg(test)]
#[path = "insert_tests.rs"]
mod tests;
