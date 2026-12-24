//! VIRTUAL generated columns whose expressions must not be put in the place of their references: an outer join can
//! make the columns NULL, or grouping sets can. PostgreSQL keeps such an expression below the join or the grouping step
//! with a `PlaceHolderVar`; here the references stay columns, and once the `SELECT` is bound the table becomes a
//! sub-select that computes them. The planner merges that sub-select into the query where this cannot change a result.
use pgarbor_common::Result;
use pgarbor_types::TypeId;
use sqlparser::ast::{GroupByExpr, JoinOperator, Select, TableWithJoins, Expr};

use super::context::Binder;
use super::inline::is_strict_in_all;
use super::rule_walk::{walk_expr, walk_select, walk_delete, walk_update};
use super::stored::virtual_generation_exprs;
use crate::ir::{
    AccessNeeded, BoundExpr, BoundQuery, BoundSelect, BoundDelete, BoundUpdate, ColumnOrigin, ExprKind, FromItem, OutputColumn, QueryBody, RangeKind,
    TargetEntry,
};

/// Whether every table of this `SELECT` is wrapped: it has grouping sets. A statement that names a system column keeps
/// the expansion in place, since a sub-select has no system columns.
pub(super) fn begin_select(b: &mut Binder, sel: &Select) -> Result<()> {
    let system = names_system_column(&sel.to_string());
    let grouping_sets = matches!(&sel.group_by, GroupByExpr::Expressions(items, _) if items.iter().any(|item| match item {
        Expr::GroupingSets(_) | Expr::Rollup(_) | Expr::Cube(_) => true,
        Expr::Tuple(members) => members.is_empty(),
        _ => false,
    }));
    let scope = b.scope_mut()?;
    scope.virtual_wrap.allowed = !system;
    scope.virtual_wrap.all = grouping_sets;
    Ok(())
}

fn names_system_column(statement: &str) -> bool {
    let text = statement.to_ascii_lowercase();
    ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"].iter().any(|name| text.contains(name))
}

/// Whether the tables bound from here on may be wrapped: those an UPDATE or DELETE reads beside its target, unless
/// the statement names a system column or is stored for later.
pub(super) fn allow_beside_target(b: &mut Binder, items: &[TableWithJoins], allow: bool) -> Result<()> {
    let allowed = allow && !b.storing_definition && !items.iter().any(|i| names_system_column(&i.to_string()));
    b.scope_mut()?.virtual_wrap.allowed = allowed;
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
pub(super) type Expansions = Vec<(u32, Vec<(usize, BoundExpr)>)>;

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
            expansions.push((rt, virtual_generation_exprs(b, oid, rt)?));
            continue;
        }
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
            locking: Vec::new(),
        };
        if let Some(entry) = b.scope_mut()?.range_table.get_mut(index) {
            entry.kind = RangeKind::Subquery { query: Box::new(query) };
            entry.access = AccessNeeded::default();
        }
    }
    Ok(expansions)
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

/// Put the expansion of the column that `e`, `depth` levels down, refers to in its place.
fn replace(expansions: &Expansions, e: &mut BoundExpr, depth: u32) -> Result<bool> {
    let ExprKind::Column(c) = &e.kind else { return Ok(false) };
    if c.levels_up != depth {
        return Ok(false);
    }
    let slot = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1));
    let columns = expansions.iter().find(|(rt, _)| *rt == c.rt_index);
    let Some((_, found)) = columns.and_then(|(_, list)| list.iter().find(|(s, _)| Some(*s) == slot)) else {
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
