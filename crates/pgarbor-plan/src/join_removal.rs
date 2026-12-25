//! Outer joins that change nothing are left out (PG `remove_useless_joins`, `analyzejoins.c`).
//!
//! A left join gives the rows of its left side, each once, when a unique index lets at most one row of the other table
//! match and nothing above the join reads a column of that table.
use pgarbor_catalog::index_am::{default_opclass, opclass_family};
use pgarbor_catalog::model::{acl_mode, IndexMethod};
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, RulePrivilege};

use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families, is_unique_by, sort_key};
use crate::logical::{LogicalNode, LogicalPlan, LogicalSetKind, ScanSource};
use crate::plan::{JoinType, SetOpCmd, TableRef};
use crate::narrow;
use pgarbor_sql::binder::rule_walk::walk_expr;
use crate::pushdown::{expr_relids, is_volatile};

/// Take the useless joins out of `plan`. `above` are the columns read outside of WHERE and ON.
pub(crate) fn remove_useless_joins(st: &mut PlannerState, plan: &mut LogicalPlan, above: &[(u32, i16)]) -> Result<()> {
    narrow::note_above(st, plan, above.to_vec());
    // The columns a sub-query of a condition reads are not noted.
    if has_subquery(plan) {
        return Ok(());
    }
    // A removed join may have held the only reference to another table.
    while remove_one(st, plan)? {
        narrow::note_above(st, plan, above.to_vec());
    }
    only_the_contradiction(st, plan);
    Ok(())
}

/// Over one table a contradiction of constants is all that is left to test (see `push_down_quals`), also when the
/// other tables are gone only now.
fn only_the_contradiction(st: &PlannerState, plan: &mut LogicalPlan) {
    let LogicalNode::Filter(filter) = &mut plan.node else { return };
    let Some(never) = filter.quals.iter().find(|q| q.is_false_const()).cloned() else { return };
    let level = filter.input.level;
    let LogicalNode::Scan(scan) = &mut filter.input.node else { return };
    // The conditions of a table with partitions or children stay, so that pruning leaves those out unplanned.
    if !st.is_inherit_scan(level, scan.rt_index) {
        scan.quals.clear();
        filter.quals = vec![never];
    }
}

fn has_subquery(plan: &LogicalPlan) -> bool {
    let in_quals = |quals: &[BoundExpr]| quals.iter().any(|q| q.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))));
    match &plan.node {
        LogicalNode::Join(j) => in_quals(&j.quals) || has_subquery(&j.left) || has_subquery(&j.right),
        LogicalNode::Filter(f) => in_quals(&f.quals) || has_subquery(&f.input),
        // A scan's own condition may hold a sub-query that reads another relation: that shows only when it is planned.
        LogicalNode::Scan(scan) => scan
            .policies
            .iter()
            .map(|p| &p.qual)
            .chain(&scan.quals)
            .any(|q| reads_others(q, scan.rt_index)),
        _ => false,
    }
}

/// Whether a sub-query in `q` reads a relation of the query around it other than `rt`.
fn reads_others(q: &BoundExpr, rt: u32) -> bool {
    if !q.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
        return false;
    }
    let mut others = false;
    let walked = walk_expr(&mut q.clone(), 0, &mut |e, depth| {
        others |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index != rt);
        Ok(false)
    });
    others || walked.is_err()
}

/// Process uncorrelated `SubLink`s inside `expr` so that any `InitPlan`s they produce stay attached
/// to `st.subplans` even when the owning scan/relation is eliminated (matching PG `subselect.c`
/// running before outer-join removal and self-join elimination).
pub(crate) fn preserve_uncorrelated_sublinks(st: &mut PlannerState, expr: &BoundExpr) -> Result<()> {
    if !expr.contains_sublink() {
        return Ok(());
    }
    let mut found = Vec::new();
    let mut cloned = expr.clone();
    walk_expr(&mut cloned, 0, &mut |e, depth| {
        if let ExprKind::SubLink(sl) = &e.kind {
            let mut inner = sl.subquery.as_ref().clone();
            let mut outer = false;
            let _ = pgarbor_sql::binder::rule_walk::walk_query(&mut inner, depth + 1, &mut |x, d| {
                if matches!(&x.kind, ExprKind::Column(c) if c.levels_up >= d) {
                    outer = true;
                }
                Ok(false)
            });
            if !outer {
                found.push(e.clone());
            }
            return Ok(true);
        }
        Ok(false)
    })?;
    for sub in found {
        let _ = crate::subplan::process_sublinks(st, sub)?;
    }
    Ok(())
}

fn remove_one(st: &mut PlannerState, plan: &mut LogicalPlan) -> Result<bool> {
    pgarbor_common::stack::check()?;
    let level = plan.level;
    let mut removed = match &mut plan.node {
        LogicalNode::Filter(f) => return remove_one(st, &mut f.input),
        LogicalNode::Join(j) => {
            if remove_one(st, &mut j.left)? || remove_one(st, &mut j.right)? {
                let mut rels = [j.left.rels.as_slice(), j.right.rels.as_slice()].concat();
                rels.sort_unstable();
                rels.dedup();
                plan.rels.retain(|r| rels.contains(r) || st.computed.contains_key(&(level, *r)));
                return Ok(true);
            }
            let (kept, other) = match j.join_type {
                JoinType::Left if !j.lateral => (&j.left, &j.right),
                JoinType::Right if !j.lateral => (&j.right, &j.left),
                _ => return Ok(false),
            };
            let Some(above) = &j.above else { return Ok(false) };
            let LogicalNode::Scan(scan) = &other.node else { return Ok(false) };
            let rt = scan.rt_index;
            if scan.with_rowid || above.iter().any(|c| other.rels.contains(&c.0)) {
                return Ok(false);
            }
            // The columns of the other side that a condition equates with something from the kept side.
            let keys: Vec<_> = j.quals.iter().filter_map(|q| equated(q, rt)).map(|(k, op)| (k, equality_families(st, op))).collect();
            // The tables that are no longer read, which the statement still needs the right to read.
            let mut tables = Vec::new();
            match &scan.source {
                ScanSource::Table { table, is_virtual: false } if is_unique_by(st, other, &keys) => tables.push(table.clone()),
                ScanSource::Subquery(query) if is_unique_by(st, other, &keys) && plain_reads(query, &mut tables) => {}
                _ => return Ok(false),
            }
            for table in tables {
                if let Some(oid) = table.select_acl {
                    let columns = table.select_cols.clone();
                    st.unscanned.push(RulePrivilege { table: oid, mode: acl_mode::SELECT, columns, check_as: table.check_as });
                }
                st.note_relation(table.oid)?;
            }
            // PG `subselect.c` processes uncorrelated SubLinks in RLS securityQuals into InitPlans
            // before outer-join removal drops the relation; preserve them on the query plan.
            for p in &scan.policies {
                preserve_uncorrelated_sublinks(st, &p.qual)?;
            }
            kept.clone()
        }
        _ => return Ok(false),
    };
    // The values of merged sub-queries that only the join had all members of are computed from what is left.
    let computed = plan.rels.iter().filter(|rt| st.computed.contains_key(&(level, **rt)) && !removed.rels.contains(rt));
    removed.rels.extend(computed.copied().collect::<Vec<u32>>());
    removed.rels.sort_unstable();
    *plan = removed;
    Ok(true)
}

/// Whether at most one row of `query`, range entry `rt`, has given values of `keys`. Each key comes with the families
/// of the operator that compares it, one of which has to be the family that the sub-query tells rows apart by.
pub(crate) fn query_unique_by(st: &PlannerState, query: &LogicalPlan, rt: u32, keys: &[(BoundExpr, Vec<pgarbor_common::Oid>)]) -> bool {
    let slot = |(k, families): &(BoundExpr, Vec<pgarbor_common::Oid>)| {
        let column = match &k.kind {
            ExprKind::Collate(c) => &c.arg,
            _ => k,
        };
        let ExprKind::Column(c) = &column.kind else { return None };
        let own = default_opclass(st.ctx.env, column.ty.oid, IndexMethod::Btree).and_then(|o| opclass_family(st.ctx.env, o));
        if c.levels_up != 0 || c.rt_index != rt || !own.is_some_and(|f| families.contains(&f)) {
            return None;
        }
        let slot = usize::try_from(c.attnum - 1).ok()?;
        slot_collations(query, slot)?.into_iter().all(|u| collations_agree(st, u, k.collation)).then_some(slot)
    };
    let slots: Vec<usize> = keys.iter().filter_map(slot).collect();
    is_distinct_for(query, &slots)
}

/// The collations that the column at `slot` of the sub-query may be told apart by, `None` if they are not known.
fn slot_collations(query: &LogicalPlan, slot: usize) -> Option<Vec<pgarbor_common::Oid>> {
    match &query.node {
        LogicalNode::Sort(s) => slot_collations(&s.input, slot),
        LogicalNode::Limit(l) => slot_collations(&l.input, slot),
        LogicalNode::Distinct(d) => slot_collations(&d.input, slot),
        LogicalNode::SetOp(s) => Some([slot_collations(&s.left, slot)?, slot_collations(&s.right, slot)?].concat()),
        LogicalNode::Project(p) => p.exprs.get(slot).map(|e| vec![e.collation]),
        _ => None,
    }
}

/// Whether no two rows of the sub-query have the same values in the columns at `slots` (PG `query_is_distinct_for`).
fn is_distinct_for(query: &LogicalPlan, slots: &[usize]) -> bool {
    let all = |n: usize| (0..n).all(|i| slots.contains(&i));
    match &query.node {
        LogicalNode::Sort(s) => is_distinct_for(&s.input, slots),
        LogicalNode::Limit(l) => is_distinct_for(&l.input, slots),
        LogicalNode::Distinct(d) => d.key_slots.iter().all(|k| slots.contains(&(*k as usize))),
        LogicalNode::SetOp(s) => matches!(s.kind, LogicalSetKind::Setop(SetOpCmd::Intersect | SetOpCmd::Except)) && all(query.out.len()),
        LogicalNode::Project(p) if !p.has_srf => match &p.input.node {
            LogicalNode::Aggregate(a) if a.grouping_sets.is_none() => {
                a.group_exprs.iter().all(|g| slots.iter().any(|s| p.exprs.get(*s) == Some(g)))
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether `query` only reads and compares columns of tables, collected into `tables`: leaving such a query out loses
/// no other check and no effect.
fn plain_reads(query: &LogicalPlan, tables: &mut Vec<TableRef>) -> bool {
    let plain = |e: &BoundExpr| {
        !e.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_) | ExprKind::FuncCall(_)))
    };
    match &query.node {
        LogicalNode::Scan(scan) => match &scan.source {
            ScanSource::Table { table, is_virtual: false } => {
                tables.push(table.clone());
                scan.quals.iter().all(plain)
            }
            ScanSource::Subquery(inner) => scan.quals.iter().all(plain) && plain_reads(inner, tables),
            _ => false,
        },
        LogicalNode::Join(j) => j.quals.iter().all(plain) && plain_reads(&j.left, tables) && plain_reads(&j.right, tables),
        LogicalNode::Filter(f) => f.quals.iter().all(plain) && plain_reads(&f.input, tables),
        LogicalNode::Project(p) => p.exprs.iter().all(plain) && plain_reads(&p.input, tables),
        LogicalNode::Aggregate(a) => a.aggrefs.is_empty() && a.having.iter().all(plain) && a.group_exprs.iter().all(plain) && plain_reads(&a.input, tables),
        LogicalNode::Sort(s) => plain_reads(&s.input, tables),
        LogicalNode::Distinct(d) => plain_reads(&d.input, tables),
        LogicalNode::SetOp(s) => plain_reads(&s.left, tables) && plain_reads(&s.right, tables),
        _ => false,
    }
}

/// The column of range entry `rt` in `rt.column = value`, where `value` does not read `rt`.
fn equated(q: &BoundExpr, rt: u32) -> Option<(BoundExpr, pgarbor_common::Oid)> {
    let ExprKind::Op(o) = &q.kind else { return None };
    if o.op.name != "=" || o.op.op >= pgarbor_common::FIRST_NORMAL_OID || is_volatile(q) {
        return None;
    }
    let [a, b] = o.args.as_slice() else { return None };
    let column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt);
    let free = |e: &BoundExpr| !expr_relids(e).contains(&rt);
    match (column(a) && free(b), column(b) && free(a)) {
        (true, _) => Some((sort_key(a, o.op.collation), o.op.op)),
        (_, true) => Some((sort_key(b, o.op.collation), o.op.op)),
        _ => None,
    }
}
