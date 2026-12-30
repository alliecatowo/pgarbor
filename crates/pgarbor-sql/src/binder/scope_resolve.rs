//! Column-reference resolution, whole-row references, and missing-entry diagnostics split from `scope.rs`.
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;

use super::super::context::Binder;
use super::{
    at, attnum_of, entry_at, lateral_hidden, mark_access, scope_at, scope_depth, system_attnum,
    system_type, AccessKind, NsColumn, NsItem, QueryScope, ResolvedColumn, AMBIGUOUS_ALIAS,
    MAX_FUZZY_DISTANCE,
};
use crate::diag;
use crate::ir::{BoundExpr, ColumnRef, ExprKind, PseudoRelation, RangeEntry, RangeKind, SqlValueOp};

/// Column references (level 0) inside an expression.
fn collect_refs(expr: &BoundExpr) -> Vec<ColumnRef> {
    let mut out = Vec::new();
    expr.collect_columns(0, &mut out);
    out
}

/// What reading column `index` of `item` needs `SELECT` on: that column of its own range entry, whatever
/// expression it stands for (a VIRTUAL generated column, a column of an updatable view), or the columns a
/// join merges into it.
pub(super) fn column_refs(item: &NsItem, index: usize) -> Result<Vec<ColumnRef>> {
    Ok(match item.rt_index {
        Some(rt_index) => vec![ColumnRef { levels_up: 0, rt_index, attnum: attnum_of(index)?, pos: 0 }],
        None => item.columns.get(index).map(|c| collect_refs(&c.expr)).unwrap_or_default(),
    })
}

/// [`column_refs`] of every live column: a whole-row reference reads them all.
fn whole_row_refs(item: &NsItem) -> Result<Vec<ColumnRef>> {
    let mut refs = Vec::with_capacity(item.columns.len());
    for (i, _) in item.columns.iter().enumerate().filter(|(_, c)| !c.dropped) {
        refs.extend(column_refs(item, i)?);
    }
    Ok(refs)
}

/// `(name).column`, which binds as `name.column`, reads the whole row of `name`.
pub(in crate::binder) fn mark_whole_row(b: &mut Binder, name: &str) -> Result<()> {
    let Some((level, ii)) = find_rel_item(b, None, name, None)? else { return Ok(()) };
    let refs = scope_at(b, level)?.namespace.get(ii).map(whole_row_refs).transpose()?.unwrap_or_default();
    if let Some(scope) = b.scopes.get_mut(level) {
        mark_refs(scope, &refs);
    }
    Ok(())
}

/// Record select access on the referenced columns of the innermost scope (`scope`).
pub(super) fn mark_refs(scope: &mut QueryScope, refs: &[ColumnRef]) {
    for c in refs {
        if let Some(entry) = (c.rt_index as usize).checked_sub(1).and_then(|i| scope.range_table.get_mut(i)) {
            mark_access(&mut entry.access, AccessKind::Select, c.attnum);
            // A whole-row reference reads every column.
            if c.attnum == 0 {
                for (i, column) in entry.columns.iter().enumerate() {
                    if !column.dropped {
                        mark_access(&mut entry.access, AccessKind::Select, (i + 1) as i16);
                    }
                }
            }
        }
    }
}

/// Shift references pointing at or above `expr`'s own scope out by `by` levels (PG `IncrementVarSublevelsUp`).
pub(in crate::binder) fn shift_levels(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
    if by == 0 {
        return Ok(expr);
    }
    crate::binder::rule_walk::walk_expr(&mut expr, 0, &mut |e: &mut BoundExpr, d: u32| -> Result<bool> {
        match &mut e.kind {
            ExprKind::Column(c) if c.levels_up >= d => c.levels_up += by,
            ExprKind::SqlValue(SqlValueOp::LostColumn { levels_up, .. }) if *levels_up >= d => *levels_up += by,
            ExprKind::Aggref(a) if a.levels_up >= d => a.levels_up += by,
            ExprKind::Grouping(g) if g.levels_up >= d => g.levels_up += by,
            _ => {}
        }
        Ok(false)
    })?;
    Ok(expr)
}

/// What a reference to the range column `col` reads.
pub(super) fn column_value(col: &crate::ir::RangeColumn, rt_index: u32, attnum: i16) -> BoundExpr {
    use crate::ir::ColumnMark;
    let has = match col.mark {
        ColumnMark::Gone => None,
        ColumnMark::Retyped(now) => Some(now),
        _ => return BoundExpr::column(0, rt_index, attnum, col.ty),
    };
    let op = SqlValueOp::LostColumn { rt_index, levels_up: 0, attnum, has, expected: col.ty.oid };
    BoundExpr::new(ExprKind::SqlValue(op), col.ty)
}

/// A successful column lookup before `levels_up` is applied.
pub(super) struct Found {
    /// Index into `Binder::scopes` where the column lives.
    pub(super) level: usize,
    /// Expression with `levels_up == 0` (the namespace column's expression).
    expr: BoundExpr,
    /// Columns of the innermost-relative level that the expression reads (for access marking).
    refs: Vec<ColumnRef>,
    display: (String, String),
}

/// Turn a lookup hit into the public result: shift to the right level, record access, set position.
pub(super) fn finalize(b: &mut Binder, found: Found, pos: Option<u32>) -> Result<ResolvedColumn> {
    let levels_up = scope_depth(b, found.level);
    let scope = b.scopes.get_mut(found.level).ok_or_else(|| PgError::internal("binder: scope index out of range"))?;
    mark_refs(scope, &found.refs);
    let mut expr = shift_levels(found.expr, levels_up)?;
    if let ExprKind::Column(c) = &mut expr.kind {
        c.pos = pos.unwrap_or(0);
    }
    Ok(ResolvedColumn { expr, levels_up, display: found.display })
}

/// Look `name` up among the columns of one namespace item. `Ok(None)` when absent.
fn item_column(_b: &Binder, scope: &QueryScope, level: usize, item: &NsItem, name: &str, pos: Option<u32>) -> Result<Option<Found>> {
    let mut hit: Option<(usize, &NsColumn)> = None;
    for (i, col) in item.columns.iter().enumerate() {
        if col.dropped || col.name != name {
            continue;
        }
        if hit.is_some() {
            return Err(diag::ambiguous_column(name, pos));
        }
        hit = Some((i, col));
    }
    let alias = item.alias.clone().unwrap_or_default();
    if let Some((i, col)) = hit {
        let expr = col.expr.clone();
        let refs = column_refs(item, i)?;
        return Ok(Some(Found { level, expr, refs, display: (alias, name.to_string()) }));
    }
    // System columns exist only for plain relations (PG `scanRTEForColumn`, RTE_RELATION).
    if let (Some(rt), Some(attnum)) = (item.rt_index, system_attnum(name)) {
        // `excluded` is a proposed row and not a stored one: it has none (PG gives it a composite type).
        // A view has no system columns: `old` of its rules, or the view as the target of a statement.
        let is_relation = entry_at(scope, rt).is_some_and(|e| {
            // A table with row security is one too, whatever stands in for it.
            e.access.rls_wrapper
                || matches!(e.kind, RangeKind::Relation { pseudo, rel_kind, .. }
                    if pseudo != Some(PseudoRelation::Excluded) && rel_kind != RelKind::View)
        });
        if is_relation {
            let ty = system_type(attnum);
            let expr = BoundExpr::column(0, rt, attnum, ty);
            let refs = collect_refs(&expr);
            return Ok(Some(Found { level, expr, refs, display: (alias, name.to_string()) }));
        }
    }
    Ok(None)
}

/// Unqualified lookup: innermost level first; more than one match on a level is 42702. Stored text always
/// qualified a nested query's own columns, so [`Binder::bare_outer`] passes over them.
pub(super) fn search_unqualified(b: &Binder, name: &str, pos: Option<u32>) -> Result<Option<Found>> {
    for (level, scope) in b.scopes.iter().enumerate().rev() {
        let mut hit: Option<Found> = None;
        for item in &scope.namespace {
            if !item.cols_visible || lateral_hidden(item) {
                continue;
            }
            if b.bare_outer.is_some() && level > 0 && item.rt_index.is_some() {
                continue;
            }
            if let Some(found) = item_column(b, scope, level, item, name, pos)? {
                if hit.is_some() {
                    return Err(diag::ambiguous_column(name, pos));
                }
                hit = Some(found);
            }
        }
        if hit.is_some() {
            return Ok(hit);
        }
    }
    Ok(None)
}

/// The relation that `[schema.]name` is, if there is one.
fn named_relation(b: &Binder, schema: Option<&str>, name: &str) -> Option<pgarbor_common::Oid> {
    match b.env.lookup_class(schema, name).ok()?? {
        ClassRef::Relation(oid) | ClassRef::Sequence(oid) => Some(oid),
        ClassRef::Index(_) | ClassRef::SystemIndex(_) => None,
    }
}

/// The relation a namespace item stands for when the statement wrote it without an alias (PG: `RTE_RELATION`
/// with `rte->alias == NULL`). Only such items share a name with another one, and only they are found by
/// `schema.table`.
pub(super) fn plain_relation(scope: &QueryScope, item: &NsItem) -> Option<pgarbor_common::Oid> {
    let entry = entry_at(scope, item.rt_index?)?;
    if entry.written_alias || matches!(entry.kind, RangeKind::Relation { pseudo: Some(_), .. }) {
        return None;
    }
    match item.view {
        Some(view) => Some(view.oid),
        None => entry.relation_oid(),
    }
}

/// Does the namespace item name relation `schema.name` (3-part references)? `relid` is that relation.
fn item_in_schema(scope: &QueryScope, item: &NsItem, relid: Option<pgarbor_common::Oid>, schema: &str, name: &str) -> bool {
    if let Some(found) = plain_relation(scope, item) {
        return relid == Some(found);
    }
    // The table of a constraint or default in CREATE TABLE has no OID yet.
    match item.rt_index.and_then(|rt| entry_at(scope, rt)) {
        Some(RangeEntry { kind: RangeKind::Relation { oid: 0, name: rel, pseudo: None, .. }, written_alias: false, .. }) => {
            item.schema.as_deref() == Some(schema) && rel.as_str() == name
        }
        _ => false,
    }
}

/// Find the relation item named `name` (optionally `schema.name`) visible by name, innermost level
/// first. Returns (scope index, namespace index). Two matches on one level are 42P09.
pub(in crate::binder) fn find_rel_item(b: &Binder, schema: Option<&str>, name: &str, pos: Option<u32>) -> Result<Option<(usize, usize)>> {
    let relid = schema.and_then(|s| named_relation(b, Some(s), name));
    for (level, scope) in b.scopes.iter().enumerate().rev() {
        let mut hit: Option<usize> = None;
        for (ii, item) in scope.namespace.iter().enumerate() {
            if !item.rel_visible || lateral_hidden(item) {
                continue;
            }
            // A qualified name finds the relation whatever it is called now (a stored text may rename it).
            match schema {
                Some(s) if !item_in_schema(scope, item, relid, s, name) => continue,
                None if item.alias.as_deref() != Some(name) => continue,
                _ => {}
            }
            if hit.is_some() {
                return Err(at(PgError::new(AMBIGUOUS_ALIAS, format!("table reference \"{name}\" is ambiguous")), pos));
            }
            hit = Some(ii);
        }
        if let Some(ii) = hit {
            return Ok(Some((level, ii)));
        }
    }
    Ok(None)
}

/// Qualified `[schema.]table.name` lookup.
pub(super) fn qualified_column(
    b: &mut Binder,
    schema: Option<&str>,
    table: &str,
    name: &str,
    pos: Option<u32>,
    want_error: bool,
) -> Result<Option<ResolvedColumn>> {
    let found = match find_rel_item(b, schema, table, pos)? {
        Some((level, ii)) => {
            let scope = scope_at(b, level)?;
            let item = scope.namespace.get(ii).ok_or_else(|| PgError::internal("binder: namespace index out of range"))?;
            item_column(b, scope, level, item, name, pos)?
        }
        None => {
            return if want_error { Err(error_missing_rte(b, schema, table, pos)) } else { Ok(None) };
        }
    };
    match found {
        Some(f) => finalize(b, f, pos).map(Some),
        None => {
            if want_error {
                Err(error_missing_column(b, Some(table), name, pos))
            } else {
                Ok(None)
            }
        }
    }
}

/// [`Binder::scratch`] key set while binding the USING expression of a column type change that
/// recurses to inheritors, whose rows do not have the parent's row type.
pub(in crate::binder) const INHERITED_USING: &str = "inherited USING";

/// Type of a whole-row reference: the relation's rowtype, or `record` for other range kinds.
pub(in crate::binder) fn whole_row_type(b: &Binder, scope: &QueryScope, entry: &RangeEntry, pos: Option<u32>) -> Result<TypeId> {
    // A view that was expanded still has rows of its own type.
    if let Some(view) = entry.access.view.and_then(|oid| b.env.snapshot().relation(oid))
        && view.rowtype != 0 && entry.columns.len() == view.columns.len() {
            return Ok(TypeId::of(view.rowtype));
        }
    match &entry.table().kind {
        // The synthetic relation of a table expression scope (CHECK / DEFAULT / generation
        // expressions, `stored::table_expr_scope`) has no rowtype in the catalog.
        RangeKind::Relation { oid: 0, .. } if b.scratch.contains_key(INHERITED_USING) => Err(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot convert whole-row table reference")
                .with_detail("USING expression contains a whole-row table reference."),
        ),
        RangeKind::Relation { oid: 0, .. } if scope.row_type.is_some() => Ok(scope.row_type.unwrap_or(TypeId::RECORD)),
        RangeKind::Relation { oid: 0, .. } => {
            Err(crate::diag::unsupported_construct("a whole-row reference in a table constraint expression", pos))
        }
        // A transition table has the rowtype of the table it was recorded for.
        RangeKind::Transition { table, .. } => b
            .env
            .snapshot()
            .relation(table.relation)
            .map(|rel| TypeId::of(rel.rowtype))
            .ok_or_else(|| PgError::internal(format!("binder: relation {} missing from catalog snapshot", table.relation))),
        _ => match entry.relation_oid() {
            Some(oid) => match b.env.snapshot().relation(oid) {
                Some(rel) => Ok(TypeId::of(rel.rowtype)),
                None => Err(PgError::internal(format!("binder: relation {oid} missing from catalog snapshot"))),
            },
            None => Ok(function_row_type(b, entry).unwrap_or(TypeId::RECORD)),
        },
    }
}

/// PG `makeWholeRowVar` of `RTE_FUNCTION`: a single function without ordinality that returns a named row
/// type has rows of that type. The scan has a slot for each attribute, dropped ones included.
fn function_row_type(b: &Binder, entry: &RangeEntry) -> Option<TypeId> {
    let RangeKind::Function { funcs, with_ordinality: false } = &entry.table().kind else { return None };
    let [only] = funcs.as_slice() else { return None };
    let ty = only.expr.ty;
    let fields = pgarbor_types::TypeEnv::composite_fields(b.env, ty.oid)?;
    (fields.len() == only.columns.len()).then_some(ty)
}

/// `row`, or NULL when none of the range entries `present` has a row: the whole row of a relation filled with NULLs
/// by an outer join is NULL itself, and a row of NULL columns is not.
fn null_unless_join_row(row: BoundExpr, present: &[u32]) -> BoundExpr {
    let ty = row.ty;
    let missing = present.iter().map(|&rt| {
        let arg = BoundExpr::column(0, rt, 0, TypeId::RECORD);
        BoundExpr::new(ExprKind::NullTest(Box::new(crate::ir::NullTest { arg, is_null: true, row_semantics: false })), TypeId::BOOL)
    });
    let Some(cond) = missing.reduce(|a, b| {
        BoundExpr::new(ExprKind::Bool(Box::new(crate::ir::BoolExpr { op: crate::ir::BoolOp::And, args: vec![a, b] })), TypeId::BOOL)
    }) else {
        return row;
    };
    let arms = vec![crate::ir::CaseArm { cond, result: BoundExpr::null(ty) }];
    let case = crate::ir::CaseExpr { arg: None, arms, default: Some(Box::new(row)) };
    BoundExpr::new(ExprKind::Case(Box::new(case)), ty)
}

/// The whole row of an item whose columns are not all stored: a view that is a DML target, or a table with
/// virtual columns.
/// The scan's physical tuple stores NULL in virtual slots. Use the namespace expressions
/// already bound for this alias, and keep dropped slots aligned with the composite rowtype.
/// A null-extended row from an outer join must stay NULL even if a generated expression
/// returns a constant. Real rows with only NULL fields still have a tableoid.
fn virtual_whole_row(item: &NsItem, rt: u32, ty: TypeId) -> BoundExpr {
    super::super::returning::null_unless_row(row_of_columns(item, ty), rt)
}

/// A row of the columns of an item, which is not NULL where the item has no row.
fn row_of_columns(item: &NsItem, ty: TypeId) -> BoundExpr {
    use crate::ir::RowExpr;

    let args = item.columns.iter().map(|c| {
        if c.dropped { BoundExpr::null(TypeId::TEXT) } else { c.expr.clone() }
    }).collect();
    let names = item.columns.iter().map(|c| c.name.clone()).collect();
    BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty)
}

/// Whole-row reference `t` (attnum 0 unless virtual columns require expansion) to a relation item visible by name.
pub fn whole_row(b: &mut Binder, name: &str, pos: Option<u32>) -> Result<Option<ResolvedColumn>> {
    whole_row_qualified(b, None, name, pos)
}

pub(in crate::binder) fn whole_row_qualified(b: &mut Binder, schema: Option<&str>, name: &str, pos: Option<u32>) -> Result<Option<ResolvedColumn>> {
    let Some((level, ii)) = find_rel_item(b, schema, name, pos)? else {
        return Ok(None);
    };
    let whole_of_wrapped;
    let (refs, alias, expr, origin) = {
        let scope = scope_at(b, level)?;
        let item = scope.namespace.get(ii).ok_or_else(|| PgError::internal("binder: namespace index out of range"))?;
        let Some(rt) = item.rt_index else {
            // The whole row of a join alias is a row of the columns it shows (PG `expandRecordVariable`).
            let shown: Vec<_> = item.columns.iter().filter(|c| !c.dropped && !c.hidden_from_star).collect();
            let columns = shown.iter().map(|c| (c.name.clone(), c.expr.ty));
            let ty = pgarbor_types::TypeEnv::record_shapes(b.env).named_record_type(columns)?;
            let args = shown.iter().map(|c| c.expr.clone()).collect();
            let names = shown.iter().map(|c| c.name.clone()).collect();
            let row = crate::ir::RowExpr { args, names, explicit_cast: false, join_alias: Some(name.to_string()), version: None };
            let mut expr = BoundExpr::new(ExprKind::Row(Box::new(row)), ty);
            if let Some(join) = item.join_row.as_ref().filter(|j| j.nulled) {
                expr = null_unless_join_row(expr, &join.present);
            }
            let refs = whole_row_refs(item)?;
            let found = Found { level, expr, refs, display: (name.to_string(), name.to_string()) };
            return finalize(b, found, pos).map(Some);
        };
        let entry = entry_at(scope, rt).ok_or_else(|| PgError::internal("binder: range table index out of range"))?;
        let ty = match item.view {
            Some(view) => TypeId::of(view.rowtype),
            None => whole_row_type(b, scope, entry, pos)?,
        };
        // A table that is to be wrapped has the row of the sub-select, which computes its VIRTUAL columns.
        whole_of_wrapped = scope.virtual_wrap.marked.contains(&rt).then_some(rt);
        let (expr, origin) = match &entry.table().kind {
            _ if item.view.is_some() => (virtual_whole_row(item, rt, ty), None),
            // A function in FROM that returns a base type: its whole row is that one value (PG
            // `makeWholeRowVar` with `allowScalar`).
            RangeKind::Function { funcs, with_ordinality: false }
                if funcs.len() == 1 && item.columns.len() == 1 && item.columns[0].expr.ty == funcs[0].expr.ty =>
            {
                (BoundExpr::column(0, rt, 1, funcs[0].expr.ty), None)
            }
            // The key encoder checks this shape's width against the value it is given.
            _ if ty == TypeId::RECORD => {
                let columns = item.columns.iter().map(|c| (c.name.clone(), c.expr.ty));
                let ty = pgarbor_types::TypeEnv::record_shapes(b.env).named_record_type(columns)?;
                (BoundExpr::column(0, rt, 0, ty), None)
            }
            _ if scope.virtual_wrap.expanded_in_merge_join.contains(&rt) => {
                let origin = entry.table_oid().map(|table| crate::ir::ColumnOrigin { table, attnum: 0 });
                (row_of_columns(item, ty), origin)
            }
            _ => match entry.table_oid() {
                Some(table) if whole_of_wrapped.is_none() && scope.virtual_origins.iter().any(|(_, origin)| origin.table == table) => {
                    (virtual_whole_row(item, rt, ty), Some(crate::ir::ColumnOrigin { table, attnum: 0 }))
                }
                _ => (BoundExpr::column(0, rt, 0, ty), None),
            },
        };
        (whole_row_refs(item)?, item.alias.clone().unwrap_or_default(), expr, origin)
    };
    if let (Some(rt), Some(scope)) = (whole_of_wrapped, b.scopes.get_mut(level)) {
        scope.virtual_wrap.whole.push(rt);
    }
    let found = Found { level, expr, refs, display: (alias, name.to_string()) };
    let resolved = finalize(b, found, pos)?;
    if let Some(origin) = origin {
        b.scope_mut()?.virtual_origins.push((resolved.expr.clone(), origin));
    }
    Ok(Some(resolved))
}

/// PG `errorMissingRTE`: a table name that exists but is not visible here is 42P01 "invalid
/// reference"; otherwise "missing FROM-clause entry".
pub(super) fn error_missing_rte(b: &Binder, schema: Option<&str>, name: &str, pos: Option<u32>) -> PgError {
    // An unqualified name is a WITH query first.
    let with = if schema.is_none() { super::super::cte::visible_cte(b, name) } else { None };
    let oid = if with.is_none() { named_relation(b, schema, name) } else { None };
    let is_named = |up: usize, entry: &RangeEntry| match (&entry.kind, with) {
        (RangeKind::Cte { cte_index, levels_up, .. }, Some((frame, index))) => {
            *cte_index as usize == index && frame + up + *levels_up as usize + 1 == b.cte_frames.len()
        }
        _ => oid.is_some() && entry.relation_oid() == oid,
    };
    // The first entry, innermost level first, that is this relation or has its name.
    let found = b.scopes.iter().enumerate().rev().find_map(|(level, scope)| {
        let up = b.scopes.len() - 1 - level;
        let at = scope.range_table.iter().position(|entry| entry.alias == name || is_named(up, entry))?;
        Some((level, at as u32 + 1, &scope.range_table[at].alias))
    });
    let Some((level, rt, alias)) = found else { return diag::missing_from_entry(name, pos) };
    // The relation is in FROM under an alias (`FROM colref AS c ... colref.y`).
    let sees_alias = || match find_rel_item(b, None, alias, None) {
        Ok(Some((l, item))) => l == level && b.scopes[l].namespace[item].rt_index == Some(rt),
        _ => false,
    };
    if alias != name && sees_alias() {
        return diag::invalid_from_reference_alias(name, alias, pos);
    }
    if blocked_by_join(b, name) {
        return lateral_join_reference(name, pos);
    }
    let error = diag::invalid_from_reference(name, alias, pos);
    if lateral_hint_applies(b, alias) {
        error.with_hint("To reference that table, you must mark this subquery with LATERAL.")
    } else {
        error
    }
}

/// Is `alias` on the left of a RIGHT or FULL join whose LATERAL right side is being bound?
fn blocked_by_join(b: &Binder, alias: &str) -> bool {
    b.lateral_join_blocked.iter().any(|&(level, index)| {
        b.scopes
            .get(level)
            .and_then(|scope| scope.namespace.get(index))
            .is_some_and(|item| item.alias.as_deref() == Some(alias))
    })
}

/// PG `check_lateral_ref_ok`.
fn lateral_join_reference(table: &str, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::INVALID_COLUMN_REFERENCE, format!("invalid reference to FROM-clause entry for table \"{table}\""))
            .with_detail("The combining JOIN type must be INNER or LEFT for a LATERAL reference."),
        pos,
    )
}

fn lateral_hint_applies(b: &Binder, alias: &str) -> bool {
    for (level, scope) in b.scopes.iter().enumerate().rev() {
        let mut matches =
            scope.namespace.iter().enumerate().filter(|(_, item)| item.rel_visible && item.alias.as_deref() == Some(alias));
        if let Some((index, item)) = matches.next() {
            return lateral_hidden(item)
                && matches.next().is_none()
                && b.lateral_hint_items.contains(&(level, index));
        }
    }
    false
}

/// Levenshtein distance over characters (PG `varstr_levenshtein` with unit costs).
pub(super) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Like PG `varstr_levenshtein_less_equal`: the exact distance when it is `<= max`, else `max + 1`.
fn levenshtein_le(a: &str, b: &str, max: usize) -> usize {
    let d = levenshtein(a, b);
    if d > max {
        max + 1
    } else {
        d
    }
}

/// PG `FuzzyAttrMatchState`: the best (and second best) "did you mean" candidates, plus exact
/// matches in relations that are not visible from this part of the query.
struct FuzzyState {
    distance: usize,
    first: Option<(String, String)>,
    second: Option<(String, String)>,
    exact1: Option<(String, String)>,
    exact2: Option<(String, String)>,
}

impl FuzzyState {
    fn new() -> FuzzyState {
        FuzzyState { distance: MAX_FUZZY_DISTANCE + 1, first: None, second: None, exact1: None, exact2: None }
    }
}

/// PG `updateFuzzyAttrMatchState`.
fn update_fuzzy(st: &mut FuzzyState, penalty: usize, alias: &str, actual: &str, target: &str) {
    if penalty > st.distance {
        return;
    }
    // Dropped columns have no name and are never suggested.
    if actual.is_empty() {
        return;
    }
    let matchlen = target.len();
    let max_d = st.distance + 1 - penalty;
    let mut column_distance = levenshtein_le(actual, target, max_d);
    // More than half the characters differ: not a sensible suggestion.
    if column_distance > matchlen / 2 {
        return;
    }
    column_distance += penalty;
    if column_distance < st.distance {
        st.distance = column_distance;
        st.first = Some((alias.to_string(), actual.to_string()));
        st.second = None;
    } else if column_distance == st.distance {
        if st.second.is_some() {
            // Too many matches at this distance: drop them, keep the distance.
            st.first = None;
            st.second = None;
        } else if st.first.is_some() {
            st.second = Some((alias.to_string(), actual.to_string()));
        }
    }
}

/// PG `searchRangeTableForCol`, over every range entry of every open level.
fn fuzzy_search(b: &Binder, qualifier: Option<&str>, name: &str) -> FuzzyState {
    let mut st = FuzzyState::new();
    for scope in b.scopes.iter().rev() {
        for rte in &scope.range_table {
            if matches!(rte.kind, RangeKind::Relation { pseudo: Some(PseudoRelation::Old | PseudoRelation::New), .. }) {
                // PG has no range entry for them.
                continue;
            }
            let penalty = match qualifier {
                Some(q) => levenshtein_le(q, &rte.alias, MAX_FUZZY_DISTANCE + 1),
                None => 0,
            };
            let mut exact = false;
            for col in &rte.columns {
                if col.dropped {
                    continue;
                }
                if col.name == name {
                    exact = true;
                }
                update_fuzzy(&mut st, penalty, &rte.alias, &col.name, name);
            }
            // A table has its system columns too.
            exact |= system_attnum(name).is_some() && matches!(rte.kind, RangeKind::Relation { pseudo: None, .. });
            if exact && penalty == 0 {
                let entry = (rte.alias.clone(), name.to_string());
                if st.exact1.is_none() {
                    st.exact1 = Some(entry);
                } else {
                    st.exact2 = Some(entry);
                }
            }
        }
    }
    st
}

/// PG `errorMissingColumn` for an unqualified name, as an inference element of ON CONFLICT reports it.
pub(in crate::binder) fn missing_unqualified_column(b: &Binder, name: &str, pos: Option<u32>) -> PgError {
    error_missing_column(b, None, name, pos)
}

/// PG `errorMissingColumn`: 42703 with the DETAIL/HINT PG would print.
pub(super) fn error_missing_column(b: &Binder, qualifier: Option<&str>, name: &str, pos: Option<u32>) -> PgError {
    let st = fuzzy_search(b, qualifier, name);
    if let Some((alias, _)) = st.exact1.as_ref().filter(|(alias, _)| qualifier.is_none() && blocked_by_join(b, alias)) {
        return lateral_join_reference(alias, pos);
    }
    let base = diag::undefined_column(qualifier, name, pos);
    if let Some((alias, _)) = &st.exact1 {
        return if st.exact2.is_some() {
            let e = base.with_detail(format!(
                "There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."
            ));
            if qualifier.is_none() {
                e.with_hint("Try using a table-qualified name.")
            } else {
                e
            }
        } else {
            let e = base.with_detail(format!(
                "There is a column named \"{name}\" in table \"{alias}\", but it cannot be referenced from this part of the query."
            ));
            // PG gives this hint only where the qualified name would do.
            let hidden = b.scopes.iter().flat_map(|sc| &sc.namespace).any(|item| item.alias.as_deref() == Some(alias) && lateral_hidden(item));
            if qualifier.is_none() && lateral_hint_applies(b, alias) {
                e.with_hint("To reference that column, you must mark this subquery with LATERAL.")
            } else if qualifier.is_none() && !hidden {
                e.with_hint("To reference that column, you must use a table-qualified name.")
            } else {
                e
            }
        };
    }
    match (&st.first, &st.second) {
        (None, _) => base,
        (Some((a, c)), None) => base.with_hint(format!("Perhaps you meant to reference the column \"{a}.{c}\".")),
        (Some((a1, c1)), Some((a2, c2))) => base.with_hint(format!(
            "Perhaps you meant to reference the column \"{a1}.{c1}\" or the column \"{a2}.{c2}\"."
        )),
    }
}

