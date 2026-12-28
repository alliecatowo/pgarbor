//! The one row of a sub-query without `FROM`, as a member of the `FROM` clause it was merged into (PG `RTE_RESULT`).
//!
//! `t LEFT JOIN (SELECT 1 AS x) s ON t.b` joins `t` to one row without columns; `s.x` is a value that is computed for
//! that row ([`crate::placeholder`]). Where the row changes nothing it is taken out again ([`drop_one_rows`], PG
//! `remove_useless_result_rtes`), and what was computed for it is computed for what is left in its place.
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::binder::rule_walk::walk_range;
use pgarbor_sql::ir::{AccessNeeded, BoundExpr, ExprKind, RangeEntry, RangeKind};

use crate::context::PlannerState;
use crate::logical::{LogicalFilter, LogicalNode, LogicalPlan, ScanSource};
use crate::placeholder::Computed;
use crate::plan::JoinType;
use crate::pushdown::{distribute, expr_relids};

/// The range entry of such a row.
pub(crate) fn entry() -> RangeEntry {
    RangeEntry {
        alias: "*RESULT*".into(),
        written_alias: false,
        visible: false,
        kind: RangeKind::Computed { exprs: Vec::new(), members: Vec::new() },
        columns: Vec::new(),
        lateral: false,
        access: AccessNeeded::default(),
    }
}

/// Note which entries of a `FROM` clause read the values that are computed for such a row.
pub(crate) fn note_readers(st: &mut PlannerState, entries: &[RangeEntry]) -> Result<()> {
    let level = st.current_level();
    for (rt, entry) in (1u32..).zip(entries) {
        if !entry.lateral || matches!(entry.kind, RangeKind::Computed { .. }) {
            continue;
        }
        let mut read = Vec::new();
        walk_range(std::slice::from_mut(&mut entry.clone()), 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind
                && c.levels_up == depth
            {
                read.push(c.rt_index);
            }
            Ok(false)
        })?;
        read.retain(|r| st.computed.get(&(level, *r)).is_some_and(|c| c.members.len() == 1));
        read.sort_unstable();
        read.dedup();
        st.value_readers.extend(read.into_iter().map(|r| (level, r, rt)));
    }
    Ok(())
}

/// The entry of a part of the `FROM` clause that is nothing but such a row.
fn one_row(plan: &LogicalPlan) -> Option<u32> {
    match &plan.node {
        LogicalNode::Scan(s) if matches!(s.source, ScanSource::OneRow) && s.quals.is_empty() && s.rt_index != 0 => Some(s.rt_index),
        _ => None,
    }
}

/// Like [`one_row`], also accepting a filtered `OneRow` scan (for `JOIN_SEMI` folding where its
/// quals become filter quals on the LHS; `join:4915`).
fn one_row_with_quals(plan: &LogicalPlan) -> Option<(u32, Vec<BoundExpr>)> {
    match &plan.node {
        LogicalNode::Scan(s) if matches!(s.source, ScanSource::OneRow) && s.rt_index != 0 => Some((s.rt_index, s.quals.clone())),
        LogicalNode::Filter(f) => {
            let (rt, mut qs) = one_row_with_quals(&f.input)?;
            qs.extend(f.quals.iter().cloned());
            Some((rt, qs))
        }
        _ => None,
    }
}

/// The values that can be computed for the row `rt` alone.
fn values_of(st: &PlannerState, level: u32, rt: u32) -> Vec<u32> {
    st.computed.iter().filter(|((l, _), c)| *l == level && c.members == [rt]).map(|((_, s), _)| *s).collect()
}

/// Whether `e` refers to any of `values`, following nested computed values at `level`.
fn refers_to_values(st: &PlannerState, level: u32, e: &BoundExpr, values: &[u32], seen: &mut Vec<u32>) -> bool {
    for r in expr_relids(e) {
        if values.contains(&r) {
            return true;
        }
        if !seen.contains(&r)
            && let Some(c) = st.computed.get(&(level, r))
        {
            seen.push(r);
            if c.exprs.iter().any(|(_, ce)| refers_to_values(st, level, ce, values, seen)) {
                return true;
            }
        }
    }
    false
}

/// PG `find_nested_dependent_phvs_walker`: whether any computed value evaluated at some (but not all)
/// of `siblings` (and not at `rt`) depends on one of `values`.
fn has_nested_dependent(st: &PlannerState, level: u32, rt: u32, siblings: &[u32], values: &[u32]) -> bool {
    if values.is_empty() || siblings.is_empty() {
        return false;
    }
    st.computed.iter().any(|((l, _), c)| {
            if *l != level || c.members.contains(&rt) {
                return false;
            }
            let overlaps = c.members.iter().any(|m| siblings.contains(m));
            let covers_all = siblings.iter().all(|s| c.members.contains(s));
            overlaps
                && !covers_all
                && c.exprs.iter().any(|(_, ce)| refers_to_values(st, level, ce, values, &mut Vec::new()))
        })
}

/// Whether `plan` reads one of `values` (PG `find_dependent_phvs_in_jointree`).
fn reads(st: &PlannerState, plan: &LogicalPlan, values: &[u32]) -> bool {
    let any = |quals: &[BoundExpr]| quals.iter().any(|q| expr_relids(q).iter().any(|r| values.contains(r)));
    match &plan.node {
        LogicalNode::Join(j) => any(&j.quals) || reads(st, &j.left, values) || reads(st, &j.right, values),
        LogicalNode::Filter(f) => any(&f.quals) || reads(st, &f.input, values),
        LogicalNode::Scan(s) => {
            any(&s.quals) || st.value_readers.iter().any(|(level, v, reader)| *level == plan.level && *reader == s.rt_index && values.contains(v))
        }
        _ => true,
    }
}

/// `plan`, the joins of a `FROM` clause, without the rows that change nothing.
pub(crate) fn drop_one_rows(st: &mut PlannerState, plan: LogicalPlan) -> Result<LogicalPlan> {
    if !st.has_one_rows {
        return Ok(plan);
    }
    let mut gone = Vec::new();
    let plan = reduce(st, plan, &mut gone)?;
    if gone.is_empty() { Ok(plan) } else { settle(st, plan) }
}

/// `gone` gets the rows that are taken out, which the parts above still list.
fn reduce(st: &mut PlannerState, plan: LogicalPlan, gone: &mut Vec<u32>) -> Result<LogicalPlan> {
    pgarbor_common::stack::check()?;
    let LogicalPlan { node, vars, out, rels, level } = plan;
    let node = match node {
        LogicalNode::Filter(mut f) => {
            f.input = reduce(st, f.input, gone)?;
            LogicalNode::Filter(f)
        }
        LogicalNode::Join(mut j) => {
            j.left = reduce(st, j.left, gone)?;
            j.right = reduce(st, j.right, gone)?;
            let (left, right) = (one_row(&j.left), one_row(&j.right));
            let semi_right = if j.join_type == JoinType::Semi { one_row_with_quals(&j.right) } else { None };
            let mut extra_quals = Vec::new();
            let goes = match (j.join_type, left, right) {
                (JoinType::Inner, Some(rt), _) => {
                    let values = values_of(st, level, rt);
                    let siblings: Vec<u32> = j.right.rels.iter().copied().filter(|r| !gone.contains(r) && !st.computed.contains_key(&(level, *r))).collect();
                    (!reads(st, &j.right, &values) && !has_nested_dependent(st, level, rt, &siblings, &values)).then_some((rt, true, true))
                }
                (JoinType::Inner, _, Some(rt)) => Some((rt, false, true)),
                // A row of the other side has this one as its partner or none: either way it is there once.
                (JoinType::Left, _, Some(rt)) if j.quals.iter().all(|q| matches!(q.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true)))) || values_of(st, level, rt).is_empty() => Some((rt, false, false)),
                (JoinType::Right, Some(rt), _) if j.quals.iter().all(|q| matches!(q.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true)))) || values_of(st, level, rt).is_empty() => Some((rt, true, false)),
                // PG `prepjointree.c:4050` (`case JOIN_SEMI`): a semijoin to an `RTE_RESULT` drops the RHS
                // and turns its join qual (and any pushed-down RHS filter) into a filter on the LHS.
                (JoinType::Semi, _, _) => match semi_right {
                    Some((rt, qs)) => {
                        extra_quals = qs;
                        Some((rt, false, true))
                    }
                    None => None,
                },
                _ => None,
            };
            if let Some((rt, is_left, tests)) = goes {
                gone.push(rt);
                let rest = if is_left { j.right } else { j.left };
                let there: Vec<u32> = rest.rels.iter().copied().filter(|r| !gone.contains(r)).collect();
                moved(st, level, rt, &there);
                extra_quals.extend(j.quals);
                if !tests || extra_quals.is_empty() {
                    return Ok(rest);
                }
                let (vars, out, rels) = (rest.vars.clone(), rest.out.clone(), rest.rels.clone());
                let node = LogicalNode::Filter(Box::new(LogicalFilter { input: rest, quals: extra_quals, above: None }));
                return Ok(LogicalPlan { node, vars, out, rels, level });
            }
            LogicalNode::Join(j)
        }
        other => other,
    };
    Ok(LogicalPlan { node, vars, out, rels, level })
}

/// What was computed for the row `rt` is computed for the rows of `rels` (PG `substitute_phv_relids`).
fn moved(st: &mut PlannerState, level: u32, rt: u32, rels: &[u32]) {
    let to: Vec<u32> = rels.iter().copied().filter(|r| !st.computed.contains_key(&(level, *r))).collect();
    for ((l, _), c) in &mut st.computed {
        if *l == level && c.members.contains(&rt) {
            let mut members = c.members.clone();
            members.retain(|m| *m != rt && !to.contains(m));
            members.extend(&to);
            *c = Rc::new(Computed { exprs: c.exprs.clone(), members });
        }
    }
}

/// Name anew the entries of each part, with the values that are computed there, and take conditions to where they belong.
fn settle(st: &PlannerState, plan: LogicalPlan) -> Result<LogicalPlan> {
    pgarbor_common::stack::check()?;
    let LogicalPlan { node, vars, out, mut rels, level } = plan;
    rels.retain(|r| !st.computed.contains_key(&(level, *r)));
    let node = match node {
        LogicalNode::Filter(mut f) => {
            f.input = settle(st, f.input)?;
            if matches!(f.input.node, LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_)) {
                return distribute(f.input, f.quals);
            }
            rels.clone_from(&f.input.rels);
            LogicalNode::Filter(f)
        }
        LogicalNode::Join(mut j) => {
            j.left = settle(st, j.left)?;
            j.right = settle(st, j.right)?;
            rels = j.left.rels.clone();
            if !matches!(j.join_type, JoinType::Semi | JoinType::Anti) {
                rels.extend(&j.right.rels);
            }
            LogicalNode::Join(j)
        }
        other => other,
    };
    for ((l, s), c) in &st.computed {
        if *l == level && !rels.contains(s) && c.members.iter().all(|m| rels.contains(m)) {
            rels.push(*s);
        }
    }
    rels.sort_unstable();
    Ok(LogicalPlan { node, vars, out, rels, level })
}
