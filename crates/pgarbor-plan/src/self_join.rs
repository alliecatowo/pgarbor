//! A table joined to itself on a unique key is read once (PG `remove_useless_self_joins`, `analyzejoins.c`).
//!
//! `SELECT * FROM t a, t b WHERE a.id = b.id` gives each row of `t` once, so `a` is left out: what read it reads `b`,
//! and the condition that tied the two becomes `b.id IS NOT NULL`. Only tables of one inner join are paired. An
//! `EXISTS` that asks for the same row by its key is such a join too (PG `reduce_unique_semijoins` comes first).
use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::{IndexKey, RelKind};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use pgarbor_sql::ir::{BoolOp, BoundExpr, BoundSelect, ExprKind, FromItem, JoinKind, NullTest, QueryBody, RangeEntry, RangeKind};

use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
use crate::optimizer::equivclass::may_test_null;
use crate::pull_up::put;
use crate::pushdown::{expr_relids, is_strict_for_rels, is_volatile};
use crate::semijoin::{conjunction, ranges_of, PulledUp};
use crate::simplify::split_conjuncts;

/// The relations of one inner join and the conditions that all their rows pass.
#[derive(Default)]
struct Group {
    members: Vec<u32>,
    quals: Vec<BoundExpr>,
}

fn gather(item: &FromItem, group: usize, groups: &mut Vec<Group>) {
    let Some(here) = groups.get_mut(group) else { return };
    match item {
        FromItem::Range(rt) => here.members.push(*rt),
        FromItem::Join(j) => {
            let (left, right) = match j.kind {
                JoinKind::Inner => {
                    here.quals.extend(j.quals.clone().map(split_conjuncts).unwrap_or_default());
                    (Some(group), Some(group))
                }
                JoinKind::Left | JoinKind::Semi | JoinKind::Anti => (Some(group), None),
                JoinKind::Right => (None, Some(group)),
                // A condition has nowhere to go from below a FULL JOIN.
                JoinKind::Full => return,
            };
            for (side, into) in [(&j.left, left), (&j.right, right)] {
                let into = into.unwrap_or_else(|| {
                    // What an outer join asks of the side it fills alone, the rows of that side pass before it.
                    let mut rels = Vec::new();
                    ranges_of(side, &mut rels);
                    let own = |q: &BoundExpr| {
                        let read = expr_relids(q);
                        !read.is_empty() && read.iter().all(|r| rels.contains(r))
                    };
                    let quals = j.quals.clone().map(split_conjuncts).unwrap_or_default().into_iter().filter(|q| own(q)).collect();
                    groups.push(Group { members: Vec::new(), quals });
                    groups.len() - 1
                });
                gather(side, into, groups);
            }
        }
    }
}

/// Make an outer join an inner one where a condition above it rejects the rows it fills with NULLs (PG
/// `reduce_outer_joins`, which comes first).
fn reduce(item: &mut FromItem, above: &[BoundExpr]) -> Result<()> {
    pgarbor_common::stack::check()?;
    let FromItem::Join(j) = item else { return Ok(()) };
    let filled = match j.kind {
        JoinKind::Left => Some(&j.right),
        JoinKind::Right => Some(&j.left),
        _ => None,
    };
    if let Some(filled) = filled {
        let mut rels = Vec::new();
        ranges_of(filled, &mut rels);
        for q in above {
            if is_strict_for_rels(q, &rels)? {
                j.kind = JoinKind::Inner;
                break;
            }
        }
    }
    if j.kind == JoinKind::Full {
        return Ok(());
    }
    // The condition of a join also rejects rows of a side that the join does not keep (PG `reduce_outer_joins_pass2`).
    let own = j.quals.clone().map(split_conjuncts).unwrap_or_default();
    let with_own: Vec<BoundExpr> = above.iter().chain(&own).cloned().collect();
    let (left, right): (&[BoundExpr], &[BoundExpr]) = match j.kind {
        JoinKind::Inner | JoinKind::Semi => (&with_own, &with_own),
        JoinKind::Left | JoinKind::Anti => (above, &with_own),
        JoinKind::Right => (&with_own, above),
        JoinKind::Full => (above, above),
    };
    reduce(&mut j.left, left)?;
    reduce(&mut j.right, right)
}

fn groups_of(sel: &BoundSelect) -> Vec<Group> {
    let mut groups = vec![Group { members: Vec::new(), quals: sel.where_.clone().map(split_conjuncts).unwrap_or_default() }];
    sel.from.iter().for_each(|item| gather(item, 0, &mut groups));
    groups
}

/// The column of range entry `rt` that `e` is.
fn column_of(e: &BoundExpr, rt: u32) -> Option<i16> {
    match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt => Some(c.attnum),
        _ => None,
    }
}

/// The two sides of a built-in `=`.
fn equality(q: &BoundExpr) -> Option<(&BoundExpr, &BoundExpr)> {
    match &q.kind {
        ExprKind::Op(o) if o.op.name == "=" && o.op.op < pgarbor_common::FIRST_NORMAL_OID => match o.args.as_slice() {
            [a, b] => Some((a, b)),
            _ => None,
        },
        _ => None,
    }
}

/// The constants the conditions compare the columns of `rt` with, and the collation and operator of each comparison.
fn constants(quals: &[BoundExpr], rt: u32) -> Vec<(i16, Oid, &BoundExpr, Oid)> {
    let constant = |e: &BoundExpr| expr_relids(e).is_empty() && !is_volatile(e) && !e.contains_sublink();
    quals
        .iter()
        .filter_map(|q| {
            let (a, b) = equality(q)?;
            let ExprKind::Op(o) = &q.kind else { return None };
            match (column_of(a, rt), column_of(b, rt)) {
                (Some(n), _) if constant(b) => Some((n, o.op.collation, b, o.op.op)),
                (_, Some(n)) if constant(a) => Some((n, o.op.collation, a, o.op.op)),
                _ => None,
            }
        })
        .collect()
}

/// Whether no outer join has one of `a` and `b` on a side where it does not have the other. One of the two is left
/// out, which would empty that side or move its rows across the join (PG `remove_self_joins_one_group` too keeps
/// relations apart that an outer join tells apart).
fn same_side(item: &FromItem, a: u32, b: u32) -> bool {
    let FromItem::Join(j) = item else { return true };
    let together = |side: &FromItem| {
        let mut rels = Vec::new();
        ranges_of(side, &mut rels);
        rels.contains(&a) == rels.contains(&b)
    };
    (j.kind == JoinKind::Inner || together(&j.left) && together(&j.right)) && same_side(&j.left, a, b) && same_side(&j.right, a, b)
}

/// Unwrap a plain table range entry or a simple `rls_wrapper` subquery wrapping a single table,
/// returning `(oid, only, check_as, rls_where)`.
fn relation_or_rls_wrapper(e: &RangeEntry) -> Option<(Oid, bool, Option<Oid>, Option<&BoundExpr>)> {
    if e.lateral {
        return None;
    }
    if !e.access.rls_wrapper {
        return match &e.kind {
            RangeKind::Relation { oid, only, pseudo: None, sample: None, .. } if !e.access.lock => {
                Some((*oid, *only, e.access.check_as, None))
            }
            _ => None,
        };
    }
    let RangeKind::Subquery { query } = &e.kind else { return None };
    if !query.ctes.is_empty()
        || !query.locking.is_empty()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
    {
        return None;
    }
    let QueryBody::Select(inner) = &query.body else { return None };
    if !matches!(inner.distinct, pgarbor_sql::ir::DistinctSpec::None)
        || inner.has_aggs
        || inner.has_windows
        || inner.has_target_srfs
        || inner.having.is_some()
        || !inner.group_by.exprs.is_empty()
        || inner.group_by.sets.is_some()
        || !inner.windows.is_empty()
        || !matches!(inner.from.as_slice(), [FromItem::Range(1)])
    {
        return None;
    }
    let [table] = inner.range_table.as_slice() else { return None };
    if table.lateral || table.access.lock || table.access.rls_wrapper {
        return None;
    }
    let RangeKind::Relation { oid, only, pseudo: None, sample: None, .. } = &table.kind else { return None };
    let plain_cols = inner.target_list.iter().filter(|t| !t.junk).enumerate().all(|(i, t)| {
        matches!(&t.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && usize::try_from(c.attnum) == Ok(i + 1))
    });
    if !plain_cols {
        return None;
    }
    Some((*oid, *only, table.access.check_as, inner.where_.as_ref()))
}

/// Whether at most one row of `b` goes with a row of `a`, that row itself.
fn is_same_row(st: &PlannerState, sel: &BoundSelect, a: u32, b: u32, quals: &[BoundExpr]) -> Result<bool> {
    let entry = |rt: u32| (rt as usize).checked_sub(1).and_then(|i| sel.range_table.get(i));
    let (Some(x), Some(y)) = (entry(a), entry(b)) else { return Ok(false) };
    let (Some((oid, only, check_as_x, rls_x)), Some((oid_y, only_y, check_as_y, rls_y))) =
        (relation_or_rls_wrapper(x), relation_or_rls_wrapper(y))
    else {
        return Ok(false);
    };
    if (oid, only) != (oid_y, only_y) || check_as_x != check_as_y || rls_x != rls_y || x.access.lock || y.access.lock {
        return Ok(false);
    }
    let snapshot = st.ctx.env.snapshot();
    let plain = snapshot.relation(oid).is_some_and(|r| r.kind == RelKind::Table);
    if oid < pgarbor_common::FIRST_NORMAL_OID || !plain || !only && !snapshot.inheritance_children(oid).is_empty() {
        return Ok(false);
    }
    let joined: Vec<(i16, Oid, Oid)> = quals
        .iter()
        .filter_map(|q| {
            let (l, r) = equality(q)?;
            let same = |l, r| column_of(l, a).filter(|n| column_of(r, b) == Some(*n));
            let ExprKind::Op(o) = &q.kind else { return None };
            same(l, r).or_else(|| same(r, l)).map(|n| (n, o.op.collation, o.op.op))
        })
        .collect();
    if joined.is_empty() {
        return Ok(false);
    }
    let (of_a, of_b) = (constants(quals, a), constants(quals, b));
    // PG takes the first index that shows one row of `b`, and then asks `a` for the constants that index needed. An
    // index shows nothing about an equality of another operator family than its key's (`relation_has_unique_index_for`).
    let agrees = |k: &IndexKey, collation: Oid, op: Oid| {
        collations_agree(st, k.collation, collation) && opclass_family(st.ctx.env, k.opclass).is_some_and(|f| equality_families(st, op).contains(&f))
    };
    let equated = |k: &IndexKey, n: i16| joined.iter().any(|j| j.0 == n && agrees(k, j.1, j.2));
    let indexes = snapshot.indexes_of(oid);
    let proof = indexes.iter().find(|i| {
        let keys = i.key_columns();
        i.unique && i.valid && i.immediate && i.predicate.is_none() && !keys.is_empty()
            && keys.iter().all(|k| k.column.is_some_and(|n| equated(k, n) || of_b.iter().any(|c| c.0 == n && agrees(k, c.1, c.3))))
    });
    let unique = proof.is_some_and(|i| {
        // A key that the join equates as the index does needs nothing from `a`. Any other key is proved by a constant on
        // `b`, and `a` must then have the same constant under the same comparison.
        i.key_columns().iter().filter_map(|k| k.column.map(|n| (k, n))).filter(|(k, n)| !equated(k, *n)).all(|(_, n)| {
            of_b.iter().filter(|c| c.0 == n).all(|(_, c, v, o)| of_a.iter().any(|(m, d, w, p)| *m == n && c == d && o == p && w.kind == v.kind))
        })
    });
    if !unique {
        return Ok(false);
    }
    // A LATERAL item that reads `a` may stand before `b`.
    let mut read = false;
    let mut order = Vec::new();
    sel.from.iter().for_each(|item| ranges_of(item, &mut order));
    for e in order.iter().take_while(|rt| **rt != b).filter_map(|rt| entry(*rt)) {
        walk_range(std::slice::from_mut(&mut e.clone()), 0, &mut |e, depth| {
            read |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == a);
            Ok(false)
        })?;
    }
    Ok(!read)
}

/// `q`, or `x IS NOT NULL` for the `x = x` that joining a table to itself leaves. A constant goes to the right, so that
/// a condition of both tables is seen to be one.
fn tested(st: &PlannerState, mut q: BoundExpr) -> BoundExpr {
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
            let test = NullTest { arg: a.clone(), is_null: false, row_semantics: false };
            BoundExpr::new(ExprKind::NullTest(Box::new(test)), q.ty)
        }
        _ => q,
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
fn tidy(st: &PlannerState, quals: Option<BoundExpr>, seen: &mut Vec<ExprKind>) -> Option<BoundExpr> {
    let mut out = Vec::new();
    for q in quals.map(split_conjuncts).unwrap_or_default() {
        let q = tested(st, q);
        let repeats = matches!(&q.kind, ExprKind::Bool(b) if b.op == BoolOp::And);
        if repeats || is_volatile(&q) || !seen.contains(&q.kind) {
            seen.push(q.kind.clone());
            out.push(q);
        }
    }
    conjunction(out)
}

fn tidy_item(st: &PlannerState, item: &mut FromItem, seen: &mut Vec<ExprKind>) {
    let FromItem::Join(j) = item else { return };
    if j.kind == JoinKind::Inner {
        tidy_item(st, &mut j.left, seen);
        tidy_item(st, &mut j.right, seen);
        j.quals = tidy(st, j.quals.take(), seen);
    } else {
        // What one side of an outer join says is not said for the other places.
        tidy_item(st, &mut j.left, &mut Vec::new());
        tidy_item(st, &mut j.right, &mut Vec::new());
        j.quals = tidy(st, j.quals.take(), &mut Vec::new());
    }
}

/// Leave `a` out of `sel`, whose readers read `b` instead.
fn replace(st: &mut PlannerState, sel: &mut BoundSelect, pulled: &mut [PulledUp], a: u32, b: u32) -> Result<()> {
    // PG leaves any uncorrelated InitPlan from the removed relation's RLS quals in the plan.
    let removed_rls = sel
        .range_table
        .get(a as usize - 1)
        .and_then(relation_or_rls_wrapper)
        .and_then(|(_, _, _, w)| w.cloned());
    if let Some(w) = removed_rls {
        crate::join_removal::preserve_uncorrelated_sublinks(st, &w)?;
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
        kept.access.select_cols.extend(removed.select_cols);
        kept.access.select_cols.sort_unstable();
        kept.access.select_cols.dedup();
    }
    merge_volatile(sel, a, b);
    let mut new = Some((Vec::new(), Vec::new()));
    let mut above: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
    sel.from = std::mem::take(&mut sel.from).into_iter().filter_map(|item| put(item, a, &mut new, &mut above)).collect();
    let mut seen = Vec::new();
    sel.where_ = tidy(st, conjunction(above), &mut seen);
    sel.from.iter_mut().for_each(|item| tidy_item(st, item, &mut seen));
    leave_out(st, pulled, a);
    Ok(())
}

/// Take `a` out of the sub-selects that joined it, its conditions staying with them.
fn leave_out(st: &PlannerState, pulled: &mut [PulledUp], a: u32) {
    for p in pulled {
        let mut ranges = Vec::new();
        p.from.iter().for_each(|item| ranges_of(item, &mut ranges));
        if ranges.contains(&a) {
            let mut new = Some((Vec::new(), Vec::new()));
            let mut above = std::mem::take(&mut p.quals);
            p.from = std::mem::take(&mut p.from).into_iter().filter_map(|item| put(item, a, &mut new, &mut above)).collect();
            let mut seen = Vec::new();
            p.quals = tidy(st, conjunction(above), &mut seen).map(split_conjuncts).unwrap_or_default();
            p.from.iter_mut().for_each(|item| tidy_item(st, item, &mut seen));
        }
        leave_out(st, &mut p.below, a);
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
fn join_same_row(st: &PlannerState, sel: &mut BoundSelect, pulled: &mut Vec<PulledUp>) -> Result<bool> {
    let outer = groups_of(sel).swap_remove(0);
    for (i, p) in pulled.iter().enumerate() {
        let ([FromItem::Range(b)], false, true) = (p.from.as_slice(), p.anti, p.below.is_empty()) else { continue };
        let quals = [outer.quals.as_slice(), &p.quals].concat();
        for a in &outer.members {
            // `b` is read beside every join of `sel`.
            if sel.from.iter().all(|item| same_side(item, *a, *b)) && is_same_row(st, sel, *a, *b, &quals)? {
                let p = pulled.remove(i);
                sel.from.extend(p.from);
                let mut all: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
                all.extend(p.quals);
                sel.where_ = conjunction(all);
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn next_pair(st: &PlannerState, sel: &BoundSelect, pulled: &[PulledUp]) -> Result<Option<(u32, u32)>> {
    if let Some(found) = pair_of(st, sel, &sel.from, groups_of(sel))? {
        return Ok(Some(found));
    }
    let mut waiting: Vec<&PulledUp> = pulled.iter().collect();
    while let Some(p) = waiting.pop() {
        let mut groups = vec![Group { members: Vec::new(), quals: p.quals.clone() }];
        p.from.iter().for_each(|item| gather(item, 0, &mut groups));
        if let Some(found) = pair_of(st, sel, &p.from, groups)? {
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
fn pair_of(st: &PlannerState, sel: &BoundSelect, from: &[FromItem], groups: Vec<Group>) -> Result<Option<(u32, u32)>> {
    for group in groups {
        let mut members = group.members;
        members.sort_unstable();
        let quals = with_derived(&group.quals);
        for (i, a) in members.iter().enumerate() {
            for b in members.iter().skip(i + 1) {
                pgarbor_common::stack::check()?;
                if from.iter().all(|item| same_side(item, *a, *b)) && is_same_row(st, sel, *a, *b, &quals)? {
                    return Ok(Some((*a, *b)));
                }
            }
        }
    }
    Ok(None)
}

/// `sel` without the tables it joins to themselves, `None` if there are none. `pulled` follows.
pub(crate) fn remove_self_joins(st: &mut PlannerState, sel: &BoundSelect, pulled: &mut Vec<PulledUp>) -> Result<Option<BoundSelect>> {
    let mut ranges = Vec::new();
    sel.from.iter().for_each(|item| ranges_of(item, &mut ranges));
    if !st.ctx.options.enable_self_join_elimination || ranges.len() + pulled.len() < 2 {
        return Ok(None);
    }
    let mut out = sel.clone();
    let above = out.where_.clone().map(split_conjuncts).unwrap_or_default();
    out.from.iter_mut().try_for_each(|item| reduce(item, &above))?;
    let mut changed = false;
    loop {
        if join_same_row(st, &mut out, pulled)? {
            changed = true;
        }
        let Some((a, b)) = next_pair(st, &out, pulled)? else { break };
        replace(st, &mut out, pulled, a, b)?;
        changed = true;
    }
    Ok(changed.then_some(out))
}
