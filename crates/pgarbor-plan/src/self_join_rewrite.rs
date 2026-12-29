//! Rewriting helpers for self-join elimination (see `self_join.rs`).
use pgarbor_catalog::model::RelKind;
use pgarbor_common::Result;
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_select};
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, BoundSelect, ExprKind, FromItem, JoinItem, JoinKind, LockingClause, NullTest, RangeEntry,
    RangeKind,
};

use crate::context::PlannerState;
use crate::optimizer::equivclass::may_test_null;
use crate::pushdown::{expr_relids, is_volatile};
use crate::semijoin::{conjunction, ranges_of, PulledUp};
use crate::simplify::split_conjuncts;

use super::{equality, gather, groups_of, is_same_row, relation_or_rls_wrapper, same_side, Group};

/// Relations under `item` that may be null-extended by an outer join within `item`.
fn nullable_rels(item: &FromItem, out: &mut Vec<u32>) {
    let FromItem::Join(j) = item else { return };
    nullable_rels(&j.left, out);
    nullable_rels(&j.right, out);
    match j.kind {
        JoinKind::Left | JoinKind::Semi | JoinKind::Anti => ranges_of(&j.right, out),
        JoinKind::Right => ranges_of(&j.left, out),
        JoinKind::Full => {
            ranges_of(&j.left, out);
            ranges_of(&j.right, out);
        }
        JoinKind::Inner => {}
    }
}

fn is_not_null_column(st: &PlannerState, range_table: &[RangeEntry], e: &BoundExpr, nullable: &[u32]) -> bool {
    let ExprKind::Column(c) = &e.kind else { return false };
    if c.levels_up != 0 || c.attnum <= 0 || nullable.contains(&c.rt_index) {
        return false;
    }
    let Some(entry) = (c.rt_index as usize).checked_sub(1).and_then(|i| range_table.get(i)) else {
        return false;
    };
    if entry.access.rls_wrapper {
        return false;
    }
    let RangeKind::Relation { oid, only, pseudo: None, sample: None, .. } = &entry.kind else {
        return false;
    };
    let snapshot = st.ctx.env.snapshot();
    let Some(rel) = snapshot.relation(*oid) else { return false };
    if rel.kind != RelKind::Table || (!*only && !snapshot.inheritance_children(*oid).is_empty()) {
        return false;
    }
    rel.columns.iter().any(|col| col.attnum == c.attnum && !col.dropped && col.not_null)
}

/// `q`, or `x IS NOT NULL` for the `x = x` that joining a table to itself leaves (omitted when `x`
/// is a non-nullable `NOT NULL` column). A constant goes to the right, so that a condition of both
/// tables is seen to be one.
fn tested(st: &PlannerState, range_table: &[RangeEntry], mut q: BoundExpr, nullable: &[u32]) -> Option<BoundExpr> {
    if let ExprKind::Op(o) = &mut q.kind
        && o.op.name == "="
        && o.op.op < pgarbor_common::FIRST_NORMAL_OID
        && let [a, b] = o.args.as_mut_slice()
        && a.ty.oid == b.ty.oid
        && expr_relids(a).is_empty()
        && !expr_relids(b).is_empty()
    {
        std::mem::swap(a, b);
    }
    match equality(&q) {
        Some((a, b)) if a.kind == b.kind && !expr_relids(a).is_empty() && !is_volatile(a) && matches!(&q.kind, ExprKind::Op(o) if may_test_null(st.ctx.env, o)) => {
            if is_not_null_column(st, range_table, a, nullable) {
                return None;
            }
            let test = NullTest { arg: a.clone(), is_null: false, row_semantics: false };
            Some(BoundExpr::new(ExprKind::NullTest(Box::new(test)), q.ty))
        }
        _ => Some(q),
    }
}

/// Drop the second of two equal volatile conditions that need the same tables once `a` is `b`: those of its columns,
/// or else those of the join that states it, as PostgreSQL does. This runs while the joins still tell them apart.
fn merge_volatile(sel: &mut BoundSelect, a: u32, b: u32) {
    let mut said = Vec::new();
    let mut all = Vec::new();
    sel.from.iter().for_each(|item| ranges_of(item, &mut all));
    sel.from.iter_mut().for_each(|item| merge_item(item, a, b, &mut said));
    sel.where_ = say_once(sel.where_.take(), all, a, b, &mut said);
}

fn merge_item(item: &mut FromItem, a: u32, b: u32, said: &mut Vec<(ExprKind, Vec<u32>)>) {
    let mut level = Vec::new();
    ranges_of(item, &mut level);
    let FromItem::Join(j) = item else { return };
    merge_item(&mut j.left, a, b, said);
    merge_item(&mut j.right, a, b, said);
    if j.kind == JoinKind::Inner {
        j.quals = say_once(j.quals.take(), level, a, b, said);
    }
}

fn say_once(quals: Option<BoundExpr>, mut level: Vec<u32>, a: u32, b: u32, said: &mut Vec<(ExprKind, Vec<u32>)>) -> Option<BoundExpr> {
    level.iter_mut().filter(|rt| **rt == a).for_each(|rt| *rt = b);
    level.sort_unstable();
    level.dedup();
    let mut out = quals.map(split_conjuncts).unwrap_or_default();
    out.retain(|q| {
        if !is_volatile(q) {
            return true;
        }
        let columns = expr_relids(q);
        let key = (q.kind.clone(), if columns.is_empty() { level.clone() } else { columns });
        let new = !said.contains(&key);
        if new {
            said.push(key);
        }
        new
    });
    conjunction(out)
}

/// Rewrite the conditions of one place: the tied columns are tested, and a condition is not said twice.
fn tidy(st: &PlannerState, range_table: &[RangeEntry], quals: Option<BoundExpr>, nullable: &[u32], seen: &mut Vec<ExprKind>) -> Option<BoundExpr> {
    let mut out = Vec::new();
    for q in quals.map(split_conjuncts).unwrap_or_default() {
        let Some(q) = tested(st, range_table, q, nullable) else { continue };
        let repeats = matches!(&q.kind, ExprKind::Bool(b) if b.op == BoolOp::And);
        if repeats || is_volatile(&q) || !seen.contains(&q.kind) {
            seen.push(q.kind.clone());
            out.push(q);
        }
    }
    conjunction(out)
}

fn tidy_item(st: &PlannerState, range_table: &[RangeEntry], item: &mut FromItem, seen: &mut Vec<ExprKind>) {
    let FromItem::Join(j) = item else { return };
    let mut nullable = Vec::new();
    nullable_rels(&j.left, &mut nullable);
    nullable_rels(&j.right, &mut nullable);
    if j.kind == JoinKind::Inner {
        tidy_item(st, range_table, &mut j.left, seen);
        tidy_item(st, range_table, &mut j.right, seen);
        j.quals = tidy(st, range_table, j.quals.take(), &nullable, seen);
    } else {
        // What one side of an outer join says is not said for the other places.
        tidy_item(st, range_table, &mut j.left, &mut Vec::new());
        tidy_item(st, range_table, &mut j.right, &mut Vec::new());
        j.quals = tidy(st, range_table, j.quals.take(), &nullable, &mut Vec::new());
    }
}

fn prepend(dst: &mut Vec<BoundExpr>, mut src: Vec<BoundExpr>) {
    if !src.is_empty() {
        src.append(dst);
        *dst = src;
    }
}

/// Remove range entry `rt` from `item`, placing orphaned lower quals before enclosing quals
/// (PG `remove_rel_from_jointree` + `merge_quals` in `analyzejoins.c`).
fn remove_rel_from_from(item: FromItem, rt: u32, above: &mut Vec<BoundExpr>) -> Option<FromItem> {
    match item {
        FromItem::Range(r) if r == rt => None,
        FromItem::Range(_) => Some(item),
        FromItem::Join(j) => {
            let JoinItem { kind, left, right, quals, using, using_alias, alias } = *j;
            let (mut of_left, mut of_right) = (Vec::new(), Vec::new());
            let left = remove_rel_from_from(left, rt, &mut of_left);
            let right = remove_rel_from_from(right, rt, &mut of_right);
            let mut own: Vec<BoundExpr> = quals.map(split_conjuncts).unwrap_or_default();
            // Outer and anti joins keep unmatched rows of the preserved side, so its hoisted quals go above.
            let (hoist_above, mut sub_orphans) = if matches!(kind, JoinKind::Left | JoinKind::Anti) {
                (of_left, of_right)
            } else if kind == JoinKind::Right {
                (of_right, of_left)
            } else {
                of_left.append(&mut of_right);
                (Vec::new(), of_left)
            };
            prepend(above, hoist_above);
            sub_orphans.append(&mut own);
            own = sub_orphans;
            match (left, right) {
                (Some(left), Some(right)) => {
                    Some(FromItem::Join(Box::new(JoinItem { kind, left, right, quals: conjunction(own), using, using_alias, alias })))
                }
                (left, right) => {
                    prepend(above, own);
                    left.or(right)
                }
            }
        }
    }
}

/// Leave `a` out of `sel`, whose readers read `b` instead.
pub(super) fn replace(st: &mut PlannerState, sel: &mut BoundSelect, pulled: &mut [PulledUp], a: u32, b: u32) -> Result<()> {
    // PG leaves any uncorrelated InitPlan from the removed relation's RLS quals in the plan.
    let removed_rls = sel
        .range_table
        .get(a as usize - 1)
        .and_then(relation_or_rls_wrapper)
        .and_then(|(_, _, _, w, _)| w.cloned());
    if let Some(w) = removed_rls {
        crate::join_removal::preserve_uncorrelated_sublinks(st, &w)?;
    }
    if sel.has_sublinks {
        // PG runs `SS_process_sublinks` before `remove_useless_self_joins`, so a subquery
        // referencing both `a` and `b` gets two distinct outer Params before `a` is renamed to `b`
        // (`join:8262`).
        let mentions_a = |e: &BoundExpr| {
            let mut hit = false;
            let _ = walk_expr(&mut e.clone(), 0, &mut |x, depth| {
                hit |= matches!(&x.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == a);
                Ok(false)
            });
            hit
        };
        for t in &mut sel.target_list {
            if crate::subplan::has_sublink(&t.expr) && mentions_a(&t.expr) {
                t.expr = crate::subplan::process_sublinks(st, t.expr.clone())?;
            }
        }
    }
    let mut rename = |e: &mut BoundExpr, depth: u32| {
        if let ExprKind::Column(c) = &mut e.kind
            && c.levels_up == depth
            && c.rt_index == a
        {
            c.rt_index = b;
        }
        Ok(false)
    };
    walk_select(sel, 0, &mut rename)?;
    for entry in &mut sel.range_table {
        if let RangeKind::Computed { members, .. } = &mut entry.kind {
            members.iter_mut().filter(|m| **m == a).for_each(|m| *m = b);
        }
    }
    rename_pulled(pulled, &mut rename)?;
    // What the statement needs the right to read of `a`, it needs of the table still.
    let Some(removed) = sel.range_table.get(a as usize - 1).map(|e| e.access.clone()) else { return Ok(()) };
    if let Some(kept) = sel.range_table.get_mut(b as usize - 1) {
        kept.access.select |= removed.select;
        kept.access.lock |= removed.lock;
        kept.access.update |= removed.update;
        kept.access.select_cols.extend(removed.select_cols);
        kept.access.select_cols.sort_unstable();
        kept.access.select_cols.dedup();
    }
    merge_volatile(sel, a, b);
    let mut above: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
    let mut orphans = Vec::new();
    sel.from = std::mem::take(&mut sel.from)
        .into_iter()
        .filter_map(|item| remove_rel_from_from(item, a, &mut orphans))
        .collect();
    prepend(&mut above, orphans);
    let mut nullable = Vec::new();
    sel.from.iter().for_each(|item| nullable_rels(item, &mut nullable));
    let mut seen = Vec::new();
    sel.where_ = tidy(st, &sel.range_table, conjunction(above), &nullable, &mut seen);
    sel.from.iter_mut().for_each(|item| tidy_item(st, &sel.range_table, item, &mut seen));
    leave_out(st, &sel.range_table, pulled, a);
    Ok(())
}

/// Take `a` out of the sub-selects that joined it, its conditions staying with them.
fn leave_out(st: &PlannerState, range_table: &[RangeEntry], pulled: &mut [PulledUp], a: u32) {
    for p in pulled {
        let mut ranges = Vec::new();
        p.from.iter().for_each(|item| ranges_of(item, &mut ranges));
        if ranges.contains(&a) {
            let mut above = std::mem::take(&mut p.quals);
            let mut orphans = Vec::new();
            p.from = std::mem::take(&mut p.from)
                .into_iter()
                .filter_map(|item| remove_rel_from_from(item, a, &mut orphans))
                .collect();
            prepend(&mut above, orphans);
            let mut nullable = Vec::new();
            p.from.iter().for_each(|item| nullable_rels(item, &mut nullable));
            let mut seen = Vec::new();
            p.quals = tidy(st, range_table, conjunction(above), &nullable, &mut seen).map(split_conjuncts).unwrap_or_default();
            p.from.iter_mut().for_each(|item| tidy_item(st, range_table, item, &mut seen));
        }
        leave_out(st, range_table, &mut p.below, a);
    }
}

fn rename_pulled(pulled: &mut [PulledUp], rename: &mut pgarbor_sql::binder::rule_walk::Visit<'_>) -> Result<()> {
    for p in pulled {
        pgarbor_common::stack::check()?;
        for item in &mut p.from {
            walk_from(item, 0, rename)?;
        }
        for q in &mut p.quals {
            walk_expr(q, 0, rename)?;
        }
        rename_pulled(&mut p.below, rename)?;
    }
    Ok(())
}

/// Turn an `EXISTS` for the very row of a table of `sel` into a join with it.
pub(super) fn join_same_row(st: &PlannerState, sel: &mut BoundSelect, pulled: &mut Vec<PulledUp>, locking: &[LockingClause]) -> Result<bool> {
    let outer = groups_of(sel).swap_remove(0);
    for (i, p) in pulled.iter().enumerate() {
        let ([FromItem::Range(b)], false, true) = (p.from.as_slice(), p.anti, p.below.is_empty()) else { continue };
        let quals = [outer.quals.as_slice(), &p.quals].concat();
        for a in &outer.members {
            // `b` is read beside every join of `sel`.
            if sel.from.iter().all(|item| same_side(item, *a, *b)) && is_same_row(st, sel, *a, *b, &quals, locking)? {
                let p = pulled.remove(i);
                sel.from.extend(p.from);
                let mut all: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
                all.extend(p.quals);
                sel.where_ = conjunction(all);
                return Ok(true);
            }
        }
    }
    // Also reduce `JoinKind::Semi` already placed into `sel.from` by `semijoin::pull_up_into_from`
    // (PG `analyzejoins.c:581`: `reduce_semijoin_in_jointree`).
    let mut reduced = false;
    let range_table = sel.range_table.clone();
    fn reduce_semi(
        st: &PlannerState,
        range_table: &[RangeEntry],
        item: &mut FromItem,
        outer_quals: &[BoundExpr],
        locking: &[LockingClause],
        reduced: &mut bool,
    ) -> Result<()> {
        if *reduced {
            return Ok(());
        }
        let FromItem::Join(j) = item else { return Ok(()) };
        if j.kind == JoinKind::Semi
            && let FromItem::Range(b) = j.right
        {
            let mut left_groups = vec![Group::default()];
            gather(&j.left, 0, &mut left_groups);
            let mut quals = outer_quals.to_vec();
            quals.extend(left_groups[0].quals.iter().cloned());
            if let Some(q) = &j.quals {
                quals.extend(split_conjuncts(q.clone()));
            }
            let tmp_sel = BoundSelect { range_table: range_table.to_vec(), ..BoundSelect::empty() };
            for a in &left_groups[0].members {
                if is_same_row(st, &tmp_sel, *a, b, &quals, locking)? {
                    j.kind = JoinKind::Inner;
                    *reduced = true;
                    return Ok(());
                }
            }
        }
        let next_quals = if j.kind == JoinKind::Inner {
            let mut q = outer_quals.to_vec();
            if let Some(jq) = &j.quals {
                q.extend(split_conjuncts(jq.clone()));
            }
            q
        } else {
            outer_quals.to_vec()
        };
        reduce_semi(st, range_table, &mut j.left, &next_quals, locking, reduced)?;
        if matches!(j.kind, JoinKind::Inner | JoinKind::Semi) {
            reduce_semi(st, range_table, &mut j.right, &next_quals, locking, reduced)?;
        }
        Ok(())
    }
    let from_quals = outer.quals;
    for item in &mut sel.from {
        reduce_semi(st, &range_table, item, &from_quals, locking, &mut reduced)?;
        if reduced {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn next_pair(st: &PlannerState, sel: &BoundSelect, pulled: &[PulledUp], locking: &[LockingClause]) -> Result<Option<(u32, u32)>> {
    if let Some(found) = pair_of(st, sel, &sel.from, groups_of(sel), locking)? {
        return Ok(Some(found));
    }
    let mut waiting: Vec<&PulledUp> = pulled.iter().collect();
    while let Some(p) = waiting.pop() {
        let mut groups = vec![Group { members: Vec::new(), quals: p.quals.clone() }];
        p.from.iter().for_each(|item| gather(item, 0, &mut groups));
        if let Some(found) = pair_of(st, sel, &p.from, groups, locking)? {
            return Ok(Some(found));
        }
        waiting.extend(&p.below);
    }
    Ok(None)
}

/// `quals` and the equalities of one column of two relations that follow from both being equal to the same column of a
/// third one (PG's equivalence classes, from which `remove_self_joins_one_group` takes its join clauses).
fn with_derived(quals: &[BoundExpr]) -> Vec<BoundExpr> {
    let column = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some((c.rt_index, c.attnum)),
        _ => None,
    };
    // Both ways round: `(third column, the other one, the condition)`.
    let mut sides = Vec::new();
    for q in quals {
        let (Some((a, b)), ExprKind::Op(o)) = (equality(q), &q.kind) else { continue };
        let (Some(x), Some(y)) = (column(a), column(b)) else { continue };
        if x.0 != y.0 && a.ty == b.ty {
            sides.push((x, y, b, q, (o.op.op, o.op.collation)));
            sides.push((y, x, a, q, (o.op.op, o.op.collation)));
        }
    }
    let mut all = quals.to_vec();
    for (i, (third, x, a, like, op)) in sides.iter().enumerate() {
        for (_, y, b, _, _) in sides.iter().skip(i + 1).filter(|s| s.0 == *third && s.4 == *op) {
            if x.1 == y.1 && x.0 != y.0 {
                let mut derived = (*like).clone();
                if let ExprKind::Op(o) = &mut derived.kind {
                    o.args = vec![(*a).clone(), (*b).clone()];
                    all.push(derived);
                }
            }
        }
    }
    all
}

/// A pair to make one among the groups of the joins `from`.
fn pair_of(st: &PlannerState, sel: &BoundSelect, from: &[FromItem], groups: Vec<Group>, locking: &[LockingClause]) -> Result<Option<(u32, u32)>> {
    for group in groups {
        let mut members = group.members;
        members.sort_unstable();
        let quals = with_derived(&group.quals);
        for (i, a) in members.iter().enumerate() {
            for b in members.iter().skip(i + 1) {
                pgarbor_common::stack::check()?;
                if from.iter().all(|item| same_side(item, *a, *b)) && is_same_row(st, sel, *a, *b, &quals, locking)? {
                    return Ok(Some((*a, *b)));
                }
            }
        }
    }
    Ok(None)
}
