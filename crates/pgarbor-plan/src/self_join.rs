//! A table joined to itself on a unique key is read once (PG `remove_useless_self_joins`, `analyzejoins.c`).
//!
//! `SELECT * FROM t a, t b WHERE a.id = b.id` gives each row of `t` once, so `a` is left out: what read it reads `b`,
//! and the condition that tied the two becomes `b.id IS NOT NULL`. Only tables of one inner join are paired. An
//! `EXISTS` that asks for the same row by its key is such a join too (PG `reduce_unique_semijoins` comes first).
use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::{IndexKey, RelKind};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::rule_walk::walk_range;
use pgarbor_sql::binder::stored::bind_stored_expr;
use pgarbor_sql::ir::{BoundExpr, BoundSelect, CoercionForm, ExprKind, FromItem, JoinKind, LockingClause, QueryBody, RangeEntry, RangeKind};
use pgarbor_sql::source::SourceMap;
use pgarbor_types::catalog_data::CastContext;

use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
use crate::pushdown::{expr_relids, is_strict_for_rels, is_volatile};
use crate::semijoin::{ranges_of, PulledUp};
use crate::simplify::split_conjuncts;

#[path = "self_join_rewrite.rs"]
mod rewrite;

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

/// A plain column or normalized expression key of a unique index.
enum KeyMatcher {
    Column(i16),
    Expr(BoundExpr),
}

fn normalize_expr(e: &BoundExpr, rt: Option<u32>) -> Option<BoundExpr> {
    let mut ok = true;
    let out = e
        .clone()
        .transform(&mut |mut x: BoundExpr| {
            match &mut x.kind {
                ExprKind::Column(c) => {
                    if c.levels_up == 0 {
                        if rt.is_some_and(|want| c.rt_index != want) {
                            ok = false;
                        }
                        c.rt_index = 0;
                    } else {
                        ok = false;
                    }
                }
                ExprKind::Cast(c) => {
                    c.form = CoercionForm::Implicit;
                    c.plan.context = CastContext::Implicit;
                }
                _ => {}
            }
            Ok(x)
        })
        .ok()?;
    ok.then_some(out)
}

fn bind_index_key(st: &PlannerState, table_oid: Oid, key: &IndexKey) -> Option<KeyMatcher> {
    if let Some(col) = key.column {
        return Some(KeyMatcher::Column(col));
    }
    let stored = key.expr.as_ref()?;
    let bind_ctx = BindContext {
        env: st.ctx.env,
        session: BindSession { database: String::new() },
        io_config: st.ctx.options.io_config.clone(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(&stored.sql);
    let mut binder = Binder::new(&bind_ctx, &src);
    let bound = bind_stored_expr(&mut binder, stored, table_oid, ExprCtx::index_expr()).ok()?;
    Some(KeyMatcher::Expr(normalize_expr(&bound, None)?))
}

fn matches_key(e: &BoundExpr, rt: u32, key: &KeyMatcher) -> bool {
    match key {
        KeyMatcher::Column(n) => column_of(e, rt) == Some(*n),
        KeyMatcher::Expr(target) => {
            if is_volatile(e) || e.contains_sublink() {
                return false;
            }
            let rels = expr_relids(e);
            if rels.is_empty() || rels.iter().any(|r| *r != rt) {
                return false;
            }
            normalize_expr(e, Some(rt))
                .is_some_and(|n| n.ty == target.ty && n.collation == target.collation && n.kind == target.kind)
        }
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

/// The constants or stable pseudoconstants the conditions compare the index keys of `rt` with,
/// along with the key index, collation, expression, and operator OID of each comparison.
fn key_constants<'q>(quals: &'q [BoundExpr], rt: u32, matchers: &[(&IndexKey, KeyMatcher)]) -> Vec<(usize, Oid, &'q BoundExpr, Oid)> {
    let constant = |e: &BoundExpr| expr_relids(e).is_empty() && !is_volatile(e) && !e.contains_sublink();
    let mut out = Vec::new();
    for q in quals {
        let Some((a, b)) = equality(q) else { continue };
        let ExprKind::Op(o) = &q.kind else { continue };
        for (idx, (_, matcher)) in matchers.iter().enumerate() {
            if matches_key(a, rt, matcher) && constant(b) {
                out.push((idx, o.op.collation, b, o.op.op));
            } else if matches_key(b, rt, matcher) && constant(a) {
                out.push((idx, o.op.collation, a, o.op.op));
            }
        }
    }
    out
}

/// Two self-joined relations can merge only when they carry identical row marks (PG `kmark->markType == rmark->markType`).
fn same_row_mark(locking: &[LockingClause], a: u32, b: u32) -> bool {
    let find = |rt: u32| locking.iter().find(|c| c.of.contains(&rt));
    match (find(a), find(b)) {
        (None, None) => true,
        (Some(ma), Some(mb)) => ma.strength == mb.strength && ma.wait == mb.wait,
        _ => false,
    }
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

type RlsWrapperInfo<'a> = (Oid, bool, Option<Oid>, Option<&'a BoundExpr>, bool);

/// Unwrap a plain table range entry or a simple `rls_wrapper` subquery wrapping a single table,
/// returning `(oid, only, check_as, rls_where, lock)`.
fn relation_or_rls_wrapper(e: &RangeEntry) -> Option<RlsWrapperInfo<'_>> {
    if e.lateral {
        return None;
    }
    if !e.access.rls_wrapper {
        return match &e.kind {
            RangeKind::Relation { oid, only, pseudo: None, sample: None, .. } => {
                Some((*oid, *only, e.access.check_as, None, e.access.lock))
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
    if table.lateral || table.access.rls_wrapper {
        return None;
    }
    let RangeKind::Relation { oid, only, pseudo: None, sample: None, .. } = &table.kind else { return None };
    let plain_cols = inner.target_list.iter().filter(|t| !t.junk).enumerate().all(|(i, t)| {
        matches!(&t.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && usize::try_from(c.attnum) == Ok(i + 1))
    });
    if !plain_cols {
        return None;
    }
    Some((*oid, *only, table.access.check_as, inner.where_.as_ref(), e.access.lock || table.access.lock))
}

/// Whether at most one row of `b` goes with a row of `a`, that row itself.
fn is_same_row(st: &PlannerState, sel: &BoundSelect, a: u32, b: u32, quals: &[BoundExpr], locking: &[LockingClause]) -> Result<bool> {
    let entry = |rt: u32| (rt as usize).checked_sub(1).and_then(|i| sel.range_table.get(i));
    let (Some(x), Some(y)) = (entry(a), entry(b)) else { return Ok(false) };
    let (Some((oid_x, only_x, check_as_x, rls_x, lock_x)), Some((oid_y, only_y, check_as_y, rls_y, lock_y))) =
        (relation_or_rls_wrapper(x), relation_or_rls_wrapper(y))
    else {
        return Ok(false);
    };
    if oid_x != oid_y
        || only_x != only_y
        || check_as_x != check_as_y
        || rls_x != rls_y
        || lock_x != lock_y
        || !same_row_mark(locking, a, b)
    {
        return Ok(false);
    }
    let (oid, only) = (oid_x, only_x);
    let snapshot = st.ctx.env.snapshot();
    let plain = snapshot.relation(oid).is_some_and(|r| r.kind == RelKind::Table);
    if oid < pgarbor_common::FIRST_NORMAL_OID || !plain || !only && !snapshot.inheritance_children(oid).is_empty() {
        return Ok(false);
    }
    // PG takes the first index that shows one row of `b`, and then asks `a` for the constants that index needed. An
    // index shows nothing about an equality of another operator family than its key's (`relation_has_unique_index_for`).
    // Expression keys and degenerate constant-only matches (without join equality) are supported as in PG 18.7.
    let agrees = |k: &IndexKey, collation: Oid, op: Oid| {
        collations_agree(st, k.collation, collation) && opclass_family(st.ctx.env, k.opclass).is_some_and(|f| equality_families(st, op).contains(&f))
    };
    let mut indexes = snapshot.indexes_of(oid);
    // PG `rel->indexlist` stores indexes newest-first (descending OID). Match PG 18.7
    // `relation_has_unique_index_ext` + `match_unique_clauses`: pick the first unique index
    // satisfied by join equalities and/or `b`'s constant quals, then require `a` to carry the
    // same constant quals for every non-joined key instead of falling through to another index.
    indexes.sort_by_key(|x| std::cmp::Reverse(x.oid));
    let unique = indexes.iter().find_map(|i| {
        let keys = i.key_columns();
        if !(i.unique && i.valid && i.immediate && i.predicate.is_none() && !keys.is_empty()) {
            return None;
        }
        let matchers: Vec<(&IndexKey, KeyMatcher)> =
            keys.iter().map(|k| bind_index_key(st, oid, k).map(|m| (k, m))).collect::<Option<_>>()?;
        let joined: Vec<(usize, Oid, Oid)> = quals
            .iter()
            .filter_map(|q| {
                let (l, r) = equality(q)?;
                let ExprKind::Op(o) = &q.kind else { return None };
                let idx = matchers.iter().position(|(_, m)| {
                    (matches_key(l, a, m) && matches_key(r, b, m)) || (matches_key(r, a, m) && matches_key(l, b, m))
                })?;
                Some((idx, o.op.collation, o.op.op))
            })
            .collect();
        let equated = |idx: usize, k: &IndexKey| joined.iter().any(|j| j.0 == idx && agrees(k, j.1, j.2));
        let (of_a, of_b) = (key_constants(quals, a, &matchers), key_constants(quals, b, &matchers));
        let mut used_b: Vec<(usize, Oid, &BoundExpr, Oid)> = Vec::new();
        for (idx, (k, _)) in matchers.iter().enumerate() {
            if equated(idx, k) {
                continue;
            }
            let (_, cb, vb, ob) = of_b.iter().find(|(kb, cb, _, ob)| *kb == idx && agrees(k, *cb, *ob))?;
            used_b.push((idx, *cb, *vb, *ob));
        }
        Some(used_b.into_iter().all(|(idx, cb, vb, ob)| {
            of_a.iter().any(|(ka, ca, va, oa)| *ka == idx && *ca == cb && *oa == ob && va.kind == vb.kind)
        }))
    }).unwrap_or(false);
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

/// `sel` without the tables it joins to themselves, `None` if there are none. `pulled` follows.
pub(crate) fn remove_self_joins(
    st: &mut PlannerState,
    sel: &BoundSelect,
    pulled: &mut Vec<PulledUp>,
    locking: &[LockingClause],
) -> Result<Option<BoundSelect>> {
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
        if rewrite::join_same_row(st, &mut out, pulled, locking)? {
            changed = true;
        }
        let Some((a, b)) = rewrite::next_pair(st, &out, pulled, locking)? else { break };
        rewrite::replace(st, &mut out, pulled, a, b)?;
        changed = true;
    }
    Ok(changed.then_some(out))
}

#[cfg(test)]
#[path = "self_join_tests.rs"]
mod tests;
