//! Expressions of merged sub-queries that keep their own place (PG `PlaceHolderVar`, `util/placeholder.c`).
//!
//! `SELECT s.x FROM t LEFT JOIN (SELECT a, coalesce(b, 0) AS x FROM u) s ON t.a = s.a` cannot read `coalesce(u.b, 0)` above
//! the join: it is 0, not NULL, for a row of `t` without a partner. So `s.x` stays the name of that value. The range entry
//! of the sub-query, which is in no `FROM` clause any more, holds the expression ([`RangeKind::Computed`]), and every
//! `Column` of it stands for the value: computed once, below the join, and carried upward like the column of a table.
//!
//! | who | does what |
//! |---|---|
//! | [`crate::pull_up`] | decides at each reference between the expression and the name ([`Origins`]) |
//! | [`add_to`] | makes the entry one of the members of the smallest part of the `FROM` clause that has all it is made of |
//! | [`crate::optimizer`] | computes it where its columns meet, and lets outer joins make it NULL (`optimizer/placeholder.rs`) |
//! | [`in_projections`] | the same for a `FROM` clause that is not planned there |
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind, FromItem, JoinKind, RangeEntry, RangeKind};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::builtin_proc;

use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject};
use crate::plan::{CteBodyPlan, NodeKind, OutCol, PlanNode};
use crate::pushdown::expr_relids;
use crate::semijoin::ranges_of;

/// The columns of a merged sub-query that are names of values.
#[derive(Debug)]
pub(crate) struct Computed {
    pub exprs: Vec<(i16, BoundExpr)>,
    pub members: Vec<u32>,
}

/// Whether some construct in `e` can turn NULL into something else (PG `contain_nonstrict_functions`).
pub(crate) fn has_nonstrict(e: &BoundExpr) -> bool {
    let strict_proc = |oid| builtin_proc(oid).is_some_and(|p| p.strict);
    e.any(&mut |x| match &x.kind {
        ExprKind::Const(_)
        | ExprKind::Param(_)
        | ExprKind::Column(_)
        | ExprKind::InputRef(_)
        | ExprKind::OuterRef(_)
        | ExprKind::SqlValue(_)
        | ExprKind::Collate(_)
        | ExprKind::FieldSelect(_)
        | ExprKind::Subscript(_)
        | ExprKind::CoerceToDomain(_)
        | ExprKind::CaseTestValue => false,
        ExprKind::Op(o) => !o.op.strict,
        ExprKind::FuncCall(f) => !f.strict,
        ExprKind::Bool(b) => b.op != BoolOp::Not,
        ExprKind::Cast(c) => c.plan.steps.iter().any(|step| matches!(step, CastStep::Func { proc, .. } if !strict_proc(*proc))),
        _ => true,
    })
}

/// The outer joins of a `FROM` clause that can make the columns of each range entry NULL (PG `get_nullingrels`).
pub(crate) struct Origins(HashMap<u32, Vec<usize>>);

impl Origins {
    pub fn of(from: &[FromItem]) -> Origins {
        let mut out = HashMap::new();
        let mut joins = 0;
        for item in from {
            note_nulled(item, &mut Vec::new(), &mut joins, &mut out);
        }
        Origins(out)
    }

    /// Whether every outer join that makes the columns of `inner` NULL does the same to those of `other`.
    pub fn follows(&self, other: u32, inner: u32) -> bool {
        let of = |rt: u32| self.0.get(&rt).map(Vec::as_slice).unwrap_or_default();
        of(inner).iter().all(|join| of(other).contains(join))
    }
}

fn note_nulled(item: &FromItem, above: &mut Vec<usize>, joins: &mut usize, out: &mut HashMap<u32, Vec<usize>>) {
    match item {
        FromItem::Range(rt) => {
            out.insert(*rt, above.clone());
        }
        FromItem::Join(j) => {
            *joins += 1;
            let own = *joins;
            for (side, fills) in [(&j.left, JoinKind::Right), (&j.right, JoinKind::Left)] {
                let nulled = j.kind == fills || j.kind == JoinKind::Full;
                if nulled {
                    above.push(own);
                }
                note_nulled(side, above, joins, out);
                if nulled {
                    above.pop();
                }
            }
        }
    }
}

/// Whether an outer join within `item` can make the columns of entry `rt` NULL; `None` if `rt` is not there.
pub(crate) fn nulled_within(item: &FromItem, rt: u32) -> Option<bool> {
    match item {
        FromItem::Range(r) => (*r == rt).then_some(false),
        FromItem::Join(j) => {
            let left = nulled_within(&j.left, rt).map(|below| below || matches!(j.kind, JoinKind::Right | JoinKind::Full));
            left.or_else(|| nulled_within(&j.right, rt).map(|below| below || matches!(j.kind, JoinKind::Left | JoinKind::Full)))
        }
    }
}

/// Let the planner know the values that `entries` of the current query level name.
pub(crate) fn register(st: &mut PlannerState, entries: &[RangeEntry]) -> Result<()> {
    let level = st.current_level();
    let mut one_rows = false;
    let mut sublink_phvs: Vec<(u32, i16, BoundExpr)> = Vec::new();
    for (rt, entry) in (1u32..).zip(entries) {
        let RangeKind::Computed { exprs, members } = &entry.kind else { continue };
        if exprs.is_empty() {
            one_rows |= entry.columns.is_empty();
            continue;
        }
        let mut simple = Vec::with_capacity(exprs.len());
        for (attnum, e) in exprs {
            let e = crate::simplify::simplify_expr(st, e.clone())?;
            if e.contains_sublink() {
                sublink_phvs.push((rt, *attnum, e.clone()));
            }
            simple.push((*attnum, crate::subplan::process_sublinks(st, e)?));
        }
        st.computed.insert((level, rt), Rc::new(Computed { exprs: simple, members: members.clone() }));
    }
    if !sublink_phvs.is_empty() {
        preprocess_subquery_phvs(st, entries, &sublink_phvs)?;
    }
    if one_rows {
        st.has_one_rows = true;
        crate::one_row::note_readers(st, entries)?;
    }
    Ok(())
}

/// PG `preprocess_subquery_phvs` (`planner.c:1560`): preprocess copies of this level's PHVs
/// containing `SubLink`s that were pushed down into unmerged subqueries. The extra `InitPlan`
/// stays attached at this query level even though references resolve to the original PHV's slot.
fn preprocess_subquery_phvs(
    st: &mut PlannerState,
    entries: &[RangeEntry],
    phvs: &[(u32, i16, BoundExpr)],
) -> Result<()> {
    fn walk_expr_phvs(
        st: &mut PlannerState,
        e: &BoundExpr,
        depth: u32,
        phvs: &[(u32, i16, BoundExpr)],
    ) -> Result<()> {
        if let ExprKind::Column(c) = &e.kind {
            if c.levels_up == depth {
                if let Some((_, _, raw)) = phvs.iter().find(|(rt, att, _)| *rt == c.rt_index && *att == c.attnum) {
                    let _ = crate::subplan::process_sublinks(st, raw.clone())?;
                }
            }
            return Ok(());
        }
        if let ExprKind::SubLink(sl) = &e.kind {
            if let Some(test) = &sl.test {
                walk_expr_phvs(st, test, depth, phvs)?;
            }
            walk_query_phvs(st, &sl.subquery, depth + 1, phvs)?;
            return Ok(());
        }
        let mut children = Vec::new();
        e.for_each_child(&mut |ch| children.push(ch));
        for ch in children {
            walk_expr_phvs(st, ch, depth, phvs)?;
        }
        Ok(())
    }

    fn walk_from_phvs(
        st: &mut PlannerState,
        item: &FromItem,
        depth: u32,
        phvs: &[(u32, i16, BoundExpr)],
    ) -> Result<()> {
        if let FromItem::Join(j) = item {
            walk_from_phvs(st, &j.left, depth, phvs)?;
            walk_from_phvs(st, &j.right, depth, phvs)?;
            if let Some(q) = &j.quals {
                walk_expr_phvs(st, q, depth, phvs)?;
            }
        }
        Ok(())
    }

    fn walk_query_phvs(
        st: &mut PlannerState,
        q: &pgarbor_sql::ir::BoundQuery,
        depth: u32,
        phvs: &[(u32, i16, BoundExpr)],
    ) -> Result<()> {
        pgarbor_common::stack::check()?;
        match &q.body {
            pgarbor_sql::ir::QueryBody::Select(sel) => {
                for entry in &sel.range_table {
                    match &entry.kind {
                        RangeKind::Subquery { query } => walk_query_phvs(st, query, depth + 1, phvs)?,
                        RangeKind::Function { funcs, .. } => {
                            for f in funcs {
                                walk_expr_phvs(st, &f.expr, depth, phvs)?;
                            }
                        }
                        RangeKind::Values { values } => {
                            for row in &values.rows {
                                for e in row {
                                    walk_expr_phvs(st, e, depth, phvs)?;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for item in &sel.from {
                    walk_from_phvs(st, item, depth, phvs)?;
                }
                for te in &sel.target_list {
                    walk_expr_phvs(st, &te.expr, depth, phvs)?;
                }
                if let Some(w) = &sel.where_ {
                    walk_expr_phvs(st, w, depth, phvs)?;
                }
                if let Some(h) = &sel.having {
                    walk_expr_phvs(st, h, depth, phvs)?;
                }
            }
            pgarbor_sql::ir::QueryBody::Values(values) => {
                for row in &values.rows {
                    for e in row {
                        walk_expr_phvs(st, e, depth, phvs)?;
                    }
                }
            }
            pgarbor_sql::ir::QueryBody::SetOp(setop) => {
                walk_query_phvs(st, &setop.left, depth, phvs)?;
                walk_query_phvs(st, &setop.right, depth, phvs)?;
            }
        }
        if let Some(limit) = &q.limit {
            walk_expr_phvs(st, limit, depth, phvs)?;
        }
        if let Some(offset) = &q.offset {
            walk_expr_phvs(st, offset, depth, phvs)?;
        }
        Ok(())
    }

    for entry in entries {
        if let RangeKind::Subquery { query } = &entry.kind {
            walk_query_phvs(st, query, 1, phvs)?;
        }
    }
    Ok(())
}

/// Add to `plan`, a part of the `FROM` clause, the merged sub-queries that it has all entries of.
pub(crate) fn add_to(entries: &[RangeEntry], plan: &mut LogicalPlan) {
    for (rt, entry) in (1u32..).zip(entries) {
        if let RangeKind::Computed { exprs, members } = &entry.kind
            && !exprs.is_empty()
            && !plan.rels.contains(&rt)
            && members.iter().all(|m| plan.rels.contains(m))
        {
            plan.rels.push(rt);
            plan.rels.sort_unstable();
        }
    }
}

/// The columns that the values in `columns` are computed from, and those that these are computed from in turn.
pub(crate) fn sources(st: &PlannerState, level: u32, columns: &[(u32, i16)]) -> Vec<(u32, i16)> {
    let mut out: Vec<(u32, i16)> = Vec::new();
    let mut next: Vec<(u32, i16)> = columns.to_vec();
    while let Some((rt, attnum)) = next.pop() {
        let Some(computed) = st.computed.get(&(level, rt)) else { continue };
        for (_, e) in computed.exprs.iter().filter(|(a, _)| *a == attnum) {
            let mut read = Vec::new();
            e.collect_columns(0, &mut read);
            for c in read.iter().map(|c| (c.rt_index, c.attnum)) {
                if !out.contains(&c) {
                    out.push(c);
                    next.push(c);
                }
            }
        }
    }
    out
}

/// `e` with the expressions in the place of their names, but for those that `keep` has as they are.
pub(crate) fn spread(st: &PlannerState, level: u32, e: BoundExpr, keep: &dyn Fn(ColumnRef) -> bool) -> Result<BoundExpr> {
    if st.computed.is_empty() {
        return Ok(e);
    }
    e.transform(&mut |e: BoundExpr| {
        let ExprKind::Column(c) = &e.kind else { return Ok(e) };
        if c.levels_up != 0 || keep(*c) {
            return Ok(e);
        }
        let known = st.computed.get(&(level, c.rt_index)).and_then(|v| v.exprs.iter().find(|(a, _)| *a == c.attnum));
        match known {
            Some((_, own)) => spread(st, level, own.clone(), keep),
            None => Ok(e),
        }
    })
}

/// `plan`, a `FROM` clause that [`crate::optimizer`] does not plan, with a projection that computes the values of merged
/// sub-queries wherever all their columns are first there. `None` if there are none.
pub(crate) fn in_projections(st: &mut PlannerState, plan: &LogicalPlan) -> Result<Option<LogicalPlan>> {
    pgarbor_common::stack::check()?;
    if !matches!(plan.node, LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_)) {
        return Ok(None);
    }
    let level = plan.level;
    let there = |rt: u32| plan.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt));
    if !plan.rels.iter().any(|rt| st.computed.contains_key(&(level, *rt)) && !there(*rt)) {
        return Ok(None);
    }
    let mut out = plan.clone();
    let mut done = Vec::new();
    let below: Vec<&mut LogicalPlan> = match &mut out.node {
        LogicalNode::Join(j) => vec![&mut j.left, &mut j.right],
        LogicalNode::Filter(f) => vec![&mut f.input],
        _ => Vec::new(),
    };
    for child in below {
        done.extend(child.rels.iter().copied().filter(|rt| st.computed.contains_key(&(level, *rt))));
        if let Some(with) = in_projections(st, child)? {
            *child = with;
        }
    }
    let keep = |c: ColumnRef| done.contains(&c.rt_index);
    match &mut out.node {
        LogicalNode::Join(j) => {
            for q in &mut j.quals {
                *q = spread(st, level, q.clone(), &keep)?;
            }
            (out.vars, out.out) = match j.join_type {
                crate::plan::JoinType::Semi | crate::plan::JoinType::Anti => (j.left.vars.clone(), j.left.out.clone()),
                _ => ([j.left.vars.as_slice(), &j.right.vars].concat(), [j.left.out.as_slice(), &j.right.out].concat()),
            };
            // What is computed on the right may read the rows on the left.
            let reads_left = |plan: &LogicalPlan| {
                let mut found = false;
                each_projection(plan, &mut |p| found |= p.exprs.iter().any(|e| expr_relids(e).iter().any(|rt| j.left.rels.contains(rt))));
                found
            };
            j.lateral |= reads_left(&j.right);
        }
        LogicalNode::Filter(f) => {
            for q in &mut f.quals {
                *q = spread(st, level, q.clone(), &keep)?;
            }
            (out.vars, out.out) = (f.input.vars.clone(), f.input.out.clone());
        }
        LogicalNode::Scan(s) => {
            for q in &mut s.quals {
                *q = spread(st, level, q.clone(), &keep)?;
            }
        }
        _ => {}
    }
    let own: Vec<u32> = plan.rels.iter().copied().filter(|rt| st.computed.contains_key(&(level, *rt)) && !done.contains(rt)).collect();
    if own.is_empty() {
        return Ok(Some(out));
    }
    let (mut exprs, mut vars, mut names) = (out.vars.clone(), out.vars.clone(), out.out.clone());
    for rt in &own {
        let Some(computed) = st.computed.get(&(level, *rt)).cloned() else { continue };
        for (attnum, e) in &computed.exprs {
            let e = spread(st, level, e.clone(), &keep)?;
            vars.push(BoundExpr::column(0, *rt, *attnum, e.ty).collated(e.collation));
            names.push(OutCol { name: "?column?".into(), ty: e.ty });
            exprs.push(e);
        }
    }
    let rels = out.rels.clone();
    out.rels.retain(|rt| !own.contains(rt));
    let n_visible = exprs.len();
    let node = LogicalNode::Project(Box::new(LogicalProject { input: out, exprs, n_visible, has_srf: false }));
    Ok(Some(LogicalPlan { node, vars, out: names, rels, level }))
}

fn each_projection(plan: &LogicalPlan, f: &mut dyn FnMut(&LogicalProject)) {
    match &plan.node {
        LogicalNode::Project(p) => {
            f(p);
            each_projection(&p.input, f);
        }
        LogicalNode::Join(j) => {
            each_projection(&j.left, f);
            each_projection(&j.right, f);
        }
        LogicalNode::Filter(filter) => each_projection(&filter.input, f),
        _ => {}
    }
}

/// The range entries below `items`.
pub(crate) fn members_of(items: &[FromItem]) -> Vec<u32> {
    let mut out = Vec::new();
    items.iter().for_each(|item| ranges_of(item, &mut out));
    out
}

/// Have a projection compute the values of merged sub-queries itself that the one right below it only computes for it, in
/// the whole statement: a join with nothing between it and the result computes them in its target list.
pub(crate) fn merge_projections(st: &mut PlannerState, root: &mut PlanNode) -> Result<()> {
    if st.computed.is_empty() {
        return Ok(());
    }
    let names: HashSet<(u32, u32)> = st.computed.keys().copied().collect();
    merge_below(&names, root)?;
    for sub in &mut st.subplans {
        merge_below(&names, &mut sub.plan)?;
    }
    for cte in &mut st.ctes {
        match &mut cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => merge_below(&names, n)?,
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                merge_below(&names, non_recursive)?;
                merge_below(&names, recursive)?;
            }
        }
    }
    Ok(())
}

fn merge_below(names: &HashSet<(u32, u32)>, node: &mut PlanNode) -> Result<()> {
    pgarbor_common::stack::check()?;
    if let NodeKind::Project(p) = &mut node.kind
        && let NodeKind::Project(below) = &p.input.kind
        && below.scan.is_none()
        && below.shown.is_none()
    {
        let level = p.input.level;
        let is_name = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && names.contains(&(level, c.rt_index)));
        let computes = |i: usize, v: &BoundExpr| {
            let passed = |k: u32| below.input.vars.get(k as usize) == Some(v);
            is_name(v) && below.exprs.get(i).is_some_and(|e| e != v && !matches!(e.kind, ExprKind::InputRef(k) if passed(k)))
        };
        if p.input.vars.iter().enumerate().any(|(i, v)| computes(i, v)) {
            for e in &mut p.exprs {
                *e = e.clone().transform_down(&mut |x| {
                    let slot = match &x.kind {
                        ExprKind::InputRef(i) => Some(*i as usize),
                        _ => p.input.vars.iter().position(|v| *v == x),
                    };
                    Ok(match slot.and_then(|i| below.exprs.get(i)) {
                        Some(own) => (own.clone(), false),
                        None => (x, true),
                    })
                })?;
            }
            p.input = below.input.clone();
        }
    }
    for child in node.children_mut() {
        merge_below(names, child)?;
    }
    Ok(())
}
