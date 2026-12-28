//! VIRTUAL generated columns whose expressions must not be put in the place of their references: an outer join can
//! make the columns NULL, or grouping sets can. PostgreSQL keeps such an expression below the join or the grouping step
//! with a `PlaceHolderVar`; here the references stay columns, and once the `SELECT` is bound the table becomes a
//! sub-select that computes them. The planner merges that sub-select into the query where this cannot change a result.
use pgarbor_common::Result;
use pgarbor_types::TypeId;
use sqlparser::ast::{GroupByExpr, JoinOperator, Select, TableFactor, TableWithJoins, Expr};

use super::context::Binder;
use super::inline::is_strict_in_all;
use super::rule_walk::{walk_expr, walk_from, walk_range, walk_select, walk_delete, walk_update};
use super::scope::{system_name, system_type};
use super::stored::virtual_generation_exprs;
use crate::ir::{
    AccessNeeded, BoundExpr, BoundQuery, BoundSelect, BoundDelete, BoundMerge, BoundUpdate, ColumnOrigin, ExprKind, FromItem, MergeActionKind,
    OutputColumn, QueryBody, RangeEntry, RangeKind, RowExpr,
    TargetEntry, RangeColumn,
};

/// Every table of a `SELECT` with grouping sets is wrapped; one a join can fill with NULLs is in any query.
pub(super) fn begin_select(b: &mut Binder, sel: &Select) -> Result<()> {
    let grouping_sets = matches!(&sel.group_by, GroupByExpr::Expressions(items, _) if items.iter().any(|item| match item {
        Expr::GroupingSets(_) | Expr::Rollup(_) | Expr::Cube(_) => true,
        Expr::Tuple(members) => members.is_empty(),
        _ => false,
    }));
    let scope = b.scope_mut()?;
    scope.virtual_wrap.allowed = true;
    scope.virtual_wrap.all = grouping_sets;
    Ok(())
}

/// Whether the tables bound from here on may be wrapped: those an UPDATE or DELETE reads beside its target, unless
/// the statement is stored for later.
pub(super) fn allow_beside_target(b: &mut Binder, allow: bool) -> Result<()> {
    let allowed = allow && !b.storing_definition;
    b.scope_mut()?.virtual_wrap.allowed = allowed;
    Ok(())
}

/// Which tables of the source of `MERGE` are wrapped. An action or `RETURNING` can read the source where the target has
/// no row for it. PostgreSQL has a single table NULL there; the tables of a join are only what that join makes of them.
pub(super) fn allow_merge_source(b: &mut Binder, source: Option<&TableFactor>) -> Result<()> {
    let allowed = !b.storing_definition && source.is_some();
    let wrap = &mut b.scope_mut()?.virtual_wrap;
    wrap.allowed = allowed;
    // Stays set after the source is bound: `wrap_marked` reads it.
    wrap.all |= allowed && matches!(source, Some(TableFactor::Table { .. }));
    wrap.in_merge_join = allowed && matches!(source, Some(TableFactor::NestedJoin { .. }));
    Ok(())
}

/// For each factor of `twj` (the first one, then the right side of each join), whether a join can fill it with NULLs.
pub(super) fn nullable_factors(twj: &TableWithJoins) -> Vec<bool> {
    let mut out = vec![false];
    for join in &twj.joins {
        let (left, right) = match &join.join_operator {
            JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
            JoinOperator::FullOuter(_) => (true, true),
            _ => (false, false),
        };
        if left {
            out.iter_mut().for_each(|nullable| *nullable = true);
        }
        out.push(right);
    }
    out
}

/// Expressions to put in place of columns of one range entry once the `SELECT` is put together.
pub(super) type Expansions = Vec<(u32, Vec<(i16, BoundExpr)>)>;

/// Deal with the tables that were marked while the `SELECT` was bound. Where an outer join is all there is to it and
/// each VIRTUAL column that is read is NULL when what it is computed from is, the expressions can take the places of
/// the references after all ([`expand`]); otherwise a sub-select computes them.
pub(super) fn wrap_marked(b: &mut Binder) -> Result<Expansions> {
    let mut expansions = Vec::new();
    let whole = std::mem::take(&mut b.scope_mut()?.virtual_wrap.whole);
    for rt in std::mem::take(&mut b.scope_mut()?.virtual_wrap.marked) {
        let index = (rt as usize).saturating_sub(1);
        let Some(entry) = b.scope()?.range_table.get(index).cloned() else { continue };
        let RangeKind::Relation { oid, .. } = entry.kind else { continue };
        let generated = virtual_generation_exprs(b, oid, 1)?;
        let read = &entry.access.select_cols;
        let keep = b.scope()?.virtual_wrap.all
            || read.contains(&0)
            || whole.contains(&rt)
            || generated.iter().any(|(slot, e)| read.iter().any(|a| usize::try_from(*a) == Ok(slot + 1)) && !null_from_null(e));
        if !keep {
            expansions.push((rt, by_attnum(virtual_generation_exprs(b, oid, rt)?)));
            continue;
        }
        // The sub-select returns the system columns that are read after those of the table, and the references are
        // moved there. A whole row would take them in, so then it is one of the columns, too.
        let mut added_columns: Vec<i16> = read.iter().copied().filter(|attnum| *attnum < 0).collect();
        if !added_columns.is_empty() && (whole.contains(&rt) || read.contains(&0)) {
            added_columns.push(0);
        }
        let row_type = super::scope::whole_row_type(b, b.scope()?, &entry, None)?;
        let mut targets = Vec::with_capacity(entry.columns.len());
        let mut output = Vec::with_capacity(entry.columns.len());
        for (slot, column) in entry.columns.iter().enumerate() {
            let attnum = i16::try_from(slot + 1).unwrap_or(i16::MAX);
            let ty = if column.dropped { TypeId::of(0) } else { column.ty };
            let origin = (!column.dropped).then_some(ColumnOrigin { table: oid, attnum });
            let expr = generated
                .iter()
                .find(|(s, _)| *s == slot)
                .map_or_else(|| BoundExpr::column(0, 1, attnum, ty), |(_, e)| e.clone());
            targets.push(TargetEntry { expr, name: column.name.clone(), junk: false, origin });
            output.push(OutputColumn { name: column.name.clone(), ty, origin });
        }
        let columns = targets.len();
        let mut moved = Vec::with_capacity(added_columns.len());
        let mut added = Vec::with_capacity(added_columns.len());
        for attnum in added_columns {
            let ty = if attnum == 0 { row_type } else { system_type(attnum) };
            let name = system_name(attnum).unwrap_or("?column?").to_string();
            let place = i16::try_from(targets.len() + 1).unwrap_or(i16::MAX);
            let origin = Some(ColumnOrigin { table: oid, attnum });
            let expr = if attnum == 0 {
                let own = targets.iter().take(columns).zip(&entry.columns);
                let args = own.map(|(t, c)| if c.dropped { BoundExpr::null(TypeId::TEXT) } else { t.expr.clone() }).collect();
                let names = entry.columns.iter().map(|c| c.name.clone()).collect();
                BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty)
            } else {
                BoundExpr::column(0, 1, attnum, ty)
            };
            targets.push(TargetEntry { expr, name: name.clone(), junk: false, origin });
            output.push(OutputColumn { name: name.clone(), ty, origin });
            added.push(RangeColumn { name, ty, dropped: false, mark: Default::default() });
            moved.push((attnum, BoundExpr::column(0, rt, place, ty)));
        }
        if !moved.is_empty() {
            expansions.push((rt, moved));
        }
        let mut inner = entry.clone();
        inner.visible = true;
        inner.lateral = false;
        let has_sublinks = targets.iter().any(|t| t.expr.contains_sublink());
        let sel = BoundSelect {
            range_table: vec![inner],
            from: vec![FromItem::Range(1)],
            target_list: targets,
            has_sublinks,
            ..BoundSelect::empty()
        };
        let query = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        if let Some(entry) = b.scope_mut()?.range_table.get_mut(index) {
            entry.kind = RangeKind::Subquery { query: Box::new(query) };
            entry.access = AccessNeeded::default();
            entry.columns.extend(added);
        }
    }
    Ok(expansions)
}

/// Generation expressions, by the attribute numbers of their columns.
fn by_attnum(generated: Vec<(usize, BoundExpr)>) -> Vec<(i16, BoundExpr)> {
    generated.into_iter().map(|(slot, e)| (i16::try_from(slot + 1).unwrap_or(i16::MAX), e)).collect()
}

fn null_from_null(e: &BoundExpr) -> bool {
    let mut columns = false;
    e.walk(&mut |e| {
        columns |= matches!(e.kind, ExprKind::Column(_));
        true
    });
    columns && is_strict_in_all(&e.clone(), 0)
}

pub(super) fn expand(sel: &mut BoundSelect, expansions: Expansions) -> Result<()> {
    if expansions.is_empty() {
        return Ok(());
    }
    walk_select(sel, 0, &mut |e, depth| replace(&expansions, e, depth))
}

pub(super) fn expand_update(u: &mut BoundUpdate, expansions: &Expansions) -> Result<()> {
    walk_update(u, 0, &mut |e, depth| replace(expansions, e, depth))
}

pub(super) fn expand_delete(d: &mut BoundDelete, expansions: &Expansions) -> Result<()> {
    walk_delete(d, 0, &mut |e, depth| replace(expansions, e, depth))
}

pub(super) fn expand_merge(m: &mut BoundMerge, range_table: &mut [RangeEntry], expansions: &Expansions) -> Result<()> {
    if expansions.is_empty() {
        return Ok(());
    }
    let mut put = |e: &mut BoundExpr, depth: u32| replace(expansions, e, depth);
    walk_range(range_table, 0, &mut put)?;
    walk_from(&mut m.source, 0, &mut put)?;
    walk_expr(&mut m.join_condition, 0, &mut put)?;
    for when in &mut m.whens {
        if let Some(e) = &mut when.condition {
            walk_expr(e, 0, &mut put)?;
        }
        match &mut when.action {
            MergeActionKind::Update { assignments } => assignments.iter_mut().try_for_each(|a| walk_expr(&mut a.value, 0, &mut put))?,
            MergeActionKind::Insert { values, .. } => values.iter_mut().try_for_each(|e| walk_expr(e, 0, &mut put))?,
            MergeActionKind::Delete | MergeActionKind::DoNothing => {}
        }
    }
    m.returning.iter_mut().try_for_each(|t| walk_expr(&mut t.expr, 0, &mut put))
}

/// Put the expansion of the column that `e`, `depth` levels down, refers to in its place.
fn replace(expansions: &Expansions, e: &mut BoundExpr, depth: u32) -> Result<bool> {
    let ExprKind::Column(c) = &e.kind else { return Ok(false) };
    if c.levels_up != depth {
        return Ok(false);
    }
    let columns = expansions.iter().find(|(rt, _)| *rt == c.rt_index);
    let Some((_, found)) = columns.and_then(|(_, list)| list.iter().find(|(attnum, _)| *attnum == c.attnum)) else {
        return Ok(false);
    };
    let mut found = found.clone();
    walk_expr(&mut found, 0, &mut |e, below| {
        if let ExprKind::Column(c) = &mut e.kind
            && c.levels_up >= below
        {
            c.levels_up += depth;
        }
        Ok(false)
    })?;
    *e = found;
    Ok(true)
}
