//! Lift outer-level aggregates out of sub-selects while tracking both query depth and crossed
//! `WITH` scopes so `RangeKind::Cte::levels_up` stays exact across intermediate CTE clauses.
use std::sync::Arc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{
    BoundDelete, BoundExpr, BoundInsert, BoundQuery, BoundSelect, BoundStatement, BoundUpdate,
    ConflictAction, CteBody, ExprKind, FrameBound, FromItem, GroupingExpr, InsertSource, QueryBody,
    RangeEntry, RangeKind,
};

use crate::context::{PlannerState, OUTER_AGG_RT};
use crate::simplify::simplify_expr;

trait ScopeVisitor {
    /// Returns `true` when the node was replaced and its children should not be visited.
    fn expr(&mut self, e: &mut BoundExpr, depth: u32, withs: u32) -> Result<bool>;
    fn range(&mut self, _entry: &mut RangeEntry, _depth: u32, _withs: u32) -> Result<()> {
        Ok(())
    }
}

fn walk_expr(e: &mut BoundExpr, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    pgarbor_common::stack::check()?;
    if v.expr(e, depth, withs)? {
        return Ok(());
    }
    let mut out = Ok(());
    e.for_each_child_mut(&mut |c| {
        if out.is_ok() {
            out = walk_expr(c, depth, withs, v);
        }
    });
    out?;
    if let ExprKind::SubLink(link) = &mut e.kind {
        walk_query(Arc::make_mut(&mut link.subquery), depth + 1, withs, v)?;
    }
    Ok(())
}

fn walk_from(item: &mut FromItem, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    if let FromItem::Join(j) = item {
        walk_from(&mut j.left, depth, withs, v)?;
        walk_from(&mut j.right, depth, withs, v)?;
        if let Some(q) = &mut j.quals {
            walk_expr(q, depth, withs, v)?;
        }
    }
    Ok(())
}

fn walk_range(
    entries: &mut [RangeEntry],
    depth: u32,
    withs: u32,
    v: &mut impl ScopeVisitor,
) -> Result<()> {
    for entry in entries {
        v.range(entry, depth, withs)?;
        match &mut entry.kind {
            RangeKind::Subquery { query } => walk_query(query, depth + 1, withs, v)?,
            RangeKind::Function { funcs, .. } => {
                for func in funcs {
                    walk_expr(&mut func.expr, depth, withs, v)?;
                }
            }
            RangeKind::Values { values } => {
                for e in values.rows.iter_mut().flatten() {
                    walk_expr(e, depth, withs, v)?;
                }
            }
            RangeKind::Relation { sample, .. } => {
                for e in sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                    walk_expr(e, depth, withs, v)?;
                }
            }
            RangeKind::Computed { exprs, .. } => {
                for (_, e) in exprs {
                    walk_expr(e, depth, withs, v)?;
                }
            }
            RangeKind::Cte { .. } | RangeKind::Transition { .. } => {}
        }
    }
    Ok(())
}

fn walk_select(s: &mut BoundSelect, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    walk_range(&mut s.range_table, depth, withs, v)?;
    for item in &mut s.from {
        walk_from(item, depth, withs, v)?;
    }
    if let Some(w) = &mut s.where_ {
        walk_expr(w, depth, withs, v)?;
    }
    for t in &mut s.target_list {
        walk_expr(&mut t.expr, depth, withs, v)?;
    }
    if let Some(h) = &mut s.having {
        walk_expr(h, depth, withs, v)?;
    }
    for w in &mut s.windows {
        for e in &mut w.partition_by {
            walk_expr(e, depth, withs, v)?;
        }
        for o in &mut w.order_by {
            walk_expr(&mut o.expr, depth, withs, v)?;
        }
        for bound in [&mut w.start, &mut w.end] {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                walk_expr(e, depth, withs, v)?;
            }
        }
    }
    Ok(())
}

fn walk_query(q: &mut BoundQuery, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    pgarbor_common::stack::check()?;
    // `register_ctes` pushes `q.ctes` before planning each CTE body, so both `q.ctes` and
    // `q.body`/`limit`/`offset` see `q`'s WITH scope.
    let next_withs = withs + u32::from(!q.ctes.is_empty());
    let cte_depth = depth.max(1);
    for cte in &mut q.ctes {
        match &mut cte.body {
            CteBody::Query(cq) => walk_query(Arc::make_mut(cq), cte_depth, next_withs, v)?,
            CteBody::Modify(cs) => walk_stmt(cs, cte_depth, next_withs, v)?,
        }
    }
    match &mut q.body {
        QueryBody::Select(s) => walk_select(s, depth, next_withs, v)?,
        QueryBody::Values(vals) => {
            for e in vals.rows.iter_mut().flatten() {
                walk_expr(e, depth, next_withs, v)?;
            }
        }
        QueryBody::SetOp(so) => {
            walk_query(&mut so.left, depth, next_withs, v)?;
            walk_query(&mut so.right, depth, next_withs, v)?;
        }
    }
    for e in [&mut q.limit, &mut q.offset].into_iter().flatten() {
        walk_expr(e, depth, next_withs, v)?;
    }
    Ok(())
}

fn walk_insert(i: &mut BoundInsert, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    let next_withs = withs + u32::from(!i.ctes.is_empty());
    walk_range(&mut i.range_table, depth, next_withs, v)?;
    for cte in &mut i.ctes {
        match &mut cte.body {
            CteBody::Query(cq) => walk_query(Arc::make_mut(cq), depth + 1, next_withs, v)?,
            CteBody::Modify(cs) => walk_stmt(cs, depth + 1, next_withs, v)?,
        }
    }
    match &mut i.source {
        InsertSource::Values(rows) => {
            for e in rows.iter_mut().flatten() {
                walk_expr(e, depth, next_withs, v)?;
            }
        }
        InsertSource::Query(q) => walk_query(q, depth + 1, next_withs, v)?,
        InsertSource::DefaultValues => {}
    }
    if let Some(oc) = &mut i.on_conflict
        && let ConflictAction::DoUpdate { assignments, where_ } = &mut oc.action
    {
        for a in assignments {
            walk_expr(&mut a.value, depth, next_withs, v)?;
        }
        if let Some(w) = where_ {
            walk_expr(w, depth, next_withs, v)?;
        }
    }
    for t in &mut i.returning {
        walk_expr(&mut t.expr, depth, next_withs, v)?;
    }
    Ok(())
}

fn walk_update(u: &mut BoundUpdate, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    let next_withs = withs + u32::from(!u.ctes.is_empty());
    walk_range(&mut u.range_table, depth, next_withs, v)?;
    for cte in &mut u.ctes {
        match &mut cte.body {
            CteBody::Query(cq) => walk_query(Arc::make_mut(cq), depth + 1, next_withs, v)?,
            CteBody::Modify(cs) => walk_stmt(cs, depth + 1, next_withs, v)?,
        }
    }
    for item in &mut u.from {
        walk_from(item, depth, next_withs, v)?;
    }
    for a in &mut u.assignments {
        walk_expr(&mut a.value, depth, next_withs, v)?;
    }
    for w in u.policies.iter_mut().chain(&mut u.where_) {
        walk_expr(w, depth, next_withs, v)?;
    }
    for t in &mut u.returning {
        walk_expr(&mut t.expr, depth, next_withs, v)?;
    }
    Ok(())
}

fn walk_delete(d: &mut BoundDelete, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    let next_withs = withs + u32::from(!d.ctes.is_empty());
    walk_range(&mut d.range_table, depth, next_withs, v)?;
    for cte in &mut d.ctes {
        match &mut cte.body {
            CteBody::Query(cq) => walk_query(Arc::make_mut(cq), depth + 1, next_withs, v)?,
            CteBody::Modify(cs) => walk_stmt(cs, depth + 1, next_withs, v)?,
        }
    }
    for item in &mut d.using {
        walk_from(item, depth, next_withs, v)?;
    }
    for w in d.policies.iter_mut().chain(&mut d.where_) {
        walk_expr(w, depth, next_withs, v)?;
    }
    for t in &mut d.returning {
        walk_expr(&mut t.expr, depth, next_withs, v)?;
    }
    Ok(())
}

fn walk_stmt(s: &mut BoundStatement, depth: u32, withs: u32, v: &mut impl ScopeVisitor) -> Result<()> {
    match s {
        BoundStatement::Query(q) => walk_query(q, depth, withs, v),
        BoundStatement::Insert(i) => walk_insert(i, depth, withs, v),
        BoundStatement::Update(u) => walk_update(u, depth, withs, v),
        BoundStatement::Delete(d) => walk_delete(d, depth, withs, v),
        _ => Ok(()),
    }
}

struct LiftVisitor<'a, 'b> {
    st: &'a mut PlannerState<'b>,
    lifted: Vec<(u32, BoundExpr)>,
}

impl ScopeVisitor for LiftVisitor<'_, '_> {
    fn expr(&mut self, e: &mut BoundExpr, depth: u32, withs: u32) -> Result<bool> {
        match &e.kind {
            ExprKind::Aggref(a) if depth > 0 && a.levels_up == depth => {
                let ty = e.ty;
                let call = std::mem::replace(e, BoundExpr::null(ty));
                let call = simplify_expr(self.st, move_out(call, depth, withs)?)?;
                let index = match self.lifted.iter().find(|(_, known)| *known == call) {
                    Some((index, _)) => *index,
                    None => {
                        let index = u32::try_from(self.st.outer_aggs.len())
                            .map_err(|_| PgError::internal("too many aggregates of enclosing queries"))?;
                        self.st.outer_aggs.push(call.clone());
                        self.lifted.push((index, call));
                        index
                    }
                };
                *e = BoundExpr::column(depth, OUTER_AGG_RT + index, 1, ty);
                return Ok(true);
            }
            ExprKind::Grouping(g) if depth > 0 && g.levels_up == depth => {
                // Its arguments are positions in this level's GROUP BY, so only the level changes.
                let call = BoundExpr::new(
                    ExprKind::Grouping(Box::new(GroupingExpr { levels_up: 0, ..(**g).clone() })),
                    e.ty,
                );
                let index = u32::try_from(self.st.outer_aggs.len())
                    .map_err(|_| PgError::internal("too many aggregates of enclosing queries"))?;
                self.st.outer_aggs.push(call);
                *e = BoundExpr::column(depth, OUTER_AGG_RT + index, 1, e.ty);
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

/// Take the aggregates that `sel` evaluates but that are written inside its sub-selects (PG
/// `SS_replace_correlation_vars` on an `Aggref` with `agglevelsup > 0`). Each call becomes a reference
/// to a column of this level ([`OUTER_AGG_RT`]), so it reaches the sub-plan as a parameter like any
/// correlated column; the returned calls, in this level's terms, belong on the level's Aggregate node.
pub fn lift_outer_aggregates(st: &mut PlannerState, sel: &mut BoundSelect) -> Result<Vec<BoundExpr>> {
    let mut visitor = LiftVisitor { st, lifted: Vec::new() };
    for t in &mut sel.target_list {
        walk_expr(&mut t.expr, 0, 0, &mut visitor)?;
    }
    if let Some(h) = &mut sel.having {
        walk_expr(h, 0, 0, &mut visitor)?;
    }
    for w in &mut sel.windows {
        for e in &mut w.partition_by {
            walk_expr(e, 0, 0, &mut visitor)?;
        }
        for k in &mut w.order_by {
            walk_expr(&mut k.expr, 0, 0, &mut visitor)?;
        }
    }
    Ok(visitor.lifted.into_iter().map(|(_, call)| call).collect())
}

struct MoveOutVisitor {
    by_depth: u32,
    by_withs: u32,
}

impl ScopeVisitor for MoveOutVisitor {
    fn expr(&mut self, n: &mut BoundExpr, inner_depth: u32, _inner_withs: u32) -> Result<bool> {
        let Some(target) = inner_depth.checked_add(self.by_depth) else {
            return Ok(false);
        };
        match &mut n.kind {
            ExprKind::Column(c) if c.levels_up >= target => c.levels_up -= self.by_depth,
            ExprKind::Aggref(a) if a.levels_up >= target => a.levels_up -= self.by_depth,
            ExprKind::Grouping(g) if g.levels_up >= target => g.levels_up -= self.by_depth,
            _ => {}
        }
        Ok(false)
    }

    fn range(&mut self, entry: &mut RangeEntry, _inner_depth: u32, inner_withs: u32) -> Result<()> {
        if let RangeKind::Cte { levels_up, .. } = &mut entry.kind
            && self.by_withs > 0
        {
            if let Some(target) = inner_withs.checked_add(self.by_withs)
                && *levels_up >= target
            {
                *levels_up -= self.by_withs;
            } else if *levels_up >= inner_withs {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "outer-level aggregate cannot use a nested CTE",
                ));
            }
        }
        Ok(())
    }
}

/// Rewrite an aggregate call for the level `by_depth` query levels and `by_withs` WITH scopes out,
/// where all its outside references point.
fn move_out(mut call: BoundExpr, by_depth: u32, by_withs: u32) -> Result<BoundExpr> {
    let mut visitor = MoveOutVisitor { by_depth, by_withs };
    walk_expr(&mut call, 0, 0, &mut visitor)?;
    Ok(call)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{
        AccessNeeded, Aggref, BoundCte, OutputColumn, SubLink, SubLinkKind, TargetEntry,
    };
    use pgarbor_types::catalog_data::AggKind;
    use pgarbor_types::TypeId;

    fn empty_query(ctes: Vec<BoundCte>, sel: BoundSelect) -> BoundQuery {
        BoundQuery {
            ctes,
            body: QueryBody::Select(Box::new(sel)),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        }
    }

    fn dummy_cte(name: &str) -> BoundCte {
        BoundCte {
            search_cycle: None,
            aliases: 0,
            requires: Vec::new(),
            name: name.to_string(),
            columns: Vec::<OutputColumn>::new(),
            body: CteBody::Query(Arc::new(empty_query(Vec::new(), BoundSelect::empty()))),
            recursive: false,
            materialized: None,
            ref_count: 1,
        }
    }

    fn cte_range(levels_up: u32) -> RangeEntry {
        RangeEntry {
            alias: "c".to_string(),
            written_alias: false,
            visible: true,
            kind: RangeKind::Cte {
                cte_index: 0,
                levels_up,
                recursive_self: false,
                collations: Vec::new(),
                frame: 0,
            },
            columns: Vec::new(),
            lateral: false,
            access: AccessNeeded::default(),
        }
    }

    fn agg_with_subselect(cte_levels_up: u32, with_local_cte: bool) -> BoundExpr {
        let mut inner_sel = BoundSelect::empty();
        inner_sel.range_table.push(cte_range(cte_levels_up));
        let local_ctes = if with_local_cte {
            vec![dummy_cte("local_c")]
        } else {
            Vec::new()
        };
        let sub_expr = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: Arc::new(empty_query(local_ctes, inner_sel)),
            })),
            TypeId::INT4,
        );
        BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: 2108,
                name: "sum".to_string(),
                args: vec![sub_expr],
                direct_args: Vec::new(),
                kind: AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                variadic: false,
                levels_up: 1,
            })),
            TypeId::INT8,
        )
    }

    fn cte_levels_up_in(call: &BoundExpr) -> Option<u32> {
        let ExprKind::Aggref(a) = &call.kind else { return None };
        let ExprKind::SubLink(link) = &a.args.first()?.kind else { return None };
        let QueryBody::Select(sel) = &link.subquery.body else { return None };
        match sel.range_table.first()?.kind {
            RangeKind::Cte { levels_up, .. } => Some(levels_up),
            _ => None,
        }
    }

    #[test]
    fn move_out_decrements_outer_cte_below_intermediate_with() {
        // Aggregate lifted past 1 query level and 1 intermediate WITH; inner sub-select has no WITH.
        let moved = move_out(agg_with_subselect(1, false), 1, 1).expect("outer CTE ref moves out");
        assert_eq!(cte_levels_up_in(&moved), Some(0));

        // Inner sub-select has its own WITH: outer CTE ref starts at levels_up=2 and becomes 1.
        let moved_with_local =
            move_out(agg_with_subselect(2, true), 1, 1).expect("outer CTE ref past local WITH");
        assert_eq!(cte_levels_up_in(&moved_with_local), Some(1));
    }

    #[test]
    fn move_out_preserves_local_cte_in_agg_subselect() {
        // Inner sub-select has its own local CTE (levels_up=0 < inner_withs=1), so it stays 0.
        let moved = move_out(agg_with_subselect(0, true), 1, 1).expect("local CTE preserved");
        assert_eq!(cte_levels_up_in(&moved), Some(0));
    }

    #[test]
    fn move_out_rejects_cte_ref_into_crossed_intermediate_with() {
        // Sub-select has no local WITH; levels_up=0 targets the intermediate WITH that was crossed.
        let err = move_out(agg_with_subselect(0, false), 1, 1).expect_err("crossed WITH rejected");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "outer-level aggregate cannot use a nested CTE");

        // Sub-select has its own local WITH; levels_up=1 targets the crossed intermediate WITH.
        let err_local =
            move_out(agg_with_subselect(1, true), 1, 1).expect_err("crossed WITH past local rejected");
        assert_eq!(err_local.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err_local.message, "outer-level aggregate cannot use a nested CTE");
    }

    #[test]
    fn lift_outer_aggregates_tracks_intermediate_with_depth() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);

        let mut mid_sel = BoundSelect::empty();
        mid_sel.target_list.push(TargetEntry {
            expr: agg_with_subselect(1, false),
            name: "s".to_string(),
            junk: false,
            origin: None,
        });
        let mid_query = empty_query(vec![dummy_cte("mid")], mid_sel);

        let mut outer = BoundSelect::empty();
        outer.has_aggs = true;
        outer.target_list.push(TargetEntry {
            expr: BoundExpr::new(
                ExprKind::SubLink(Box::new(SubLink {
                    kind: SubLinkKind::Scalar,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    subquery: Arc::new(mid_query),
                })),
                TypeId::INT8,
            ),
            name: "x".to_string(),
            junk: false,
            origin: None,
        });

        let lifted = lift_outer_aggregates(&mut st, &mut outer).expect("lift succeeds");
        assert_eq!(lifted.len(), 1);
        assert_eq!(cte_levels_up_in(&lifted[0]), Some(0));
    }
}
