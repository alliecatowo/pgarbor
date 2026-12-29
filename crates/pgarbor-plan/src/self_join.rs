//! A table joined to itself on a unique key is read once (PG `remove_useless_self_joins`, `analyzejoins.c`).
//!
//! `SELECT * FROM t a, t b WHERE a.id = b.id` gives each row of `t` once, so `a` is left out: what read it reads `b`,
//! and the condition that tied the two becomes `b.id IS NOT NULL`. Only tables of one inner join are paired. An
//! `EXISTS` that asks for the same row by its key is such a join too (PG `reduce_unique_semijoins` comes first).
use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::{IndexKey, RelKind};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use pgarbor_sql::binder::stored::bind_stored_expr;
use pgarbor_sql::ir::{BoolOp, BoundExpr, BoundSelect, CoercionForm, ExprKind, FromItem, JoinItem, JoinKind, LockingClause, NullTest, QueryBody, RangeEntry, RangeKind};
use pgarbor_sql::source::SourceMap;
use pgarbor_types::catalog_data::CastContext;

use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
use crate::optimizer::equivclass::may_test_null;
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
    let (Some((oid, only, check_as_x, rls_x, lock_x)), Some((oid_y, only_y, check_as_y, rls_y, lock_y))) =
        (relation_or_rls_wrapper(x), relation_or_rls_wrapper(y))
    else {
        return Ok(false);
    };
    if (oid, only) != (oid_y, only_y)
        || check_as_x != check_as_y
        || rls_x != rls_y
        || lock_x != lock_y
        || !same_row_mark(locking, a, b)
    {
        return Ok(false);
    }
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
fn replace(st: &mut PlannerState, sel: &mut BoundSelect, pulled: &mut [PulledUp], a: u32, b: u32) -> Result<()> {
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
fn join_same_row(st: &PlannerState, sel: &mut BoundSelect, pulled: &mut Vec<PulledUp>, locking: &[LockingClause]) -> Result<bool> {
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

fn next_pair(st: &PlannerState, sel: &BoundSelect, pulled: &[PulledUp], locking: &[LockingClause]) -> Result<Option<(u32, u32)>> {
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
        if join_same_row(st, &mut out, pulled, locking)? {
            changed = true;
        }
        let Some((a, b)) = next_pair(st, &out, pulled, locking)? else { break };
        replace(st, &mut out, pulled, a, b)?;
        changed = true;
    }
    Ok(changed.then_some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{LockStrength, LockWait};

    fn lock(rt: u32, strength: LockStrength, wait: LockWait) -> LockingClause {
        LockingClause { of: vec![rt], strength, wait }
    }

    #[test]
    fn same_row_mark_requires_matching_strength_and_wait() {
        assert!(same_row_mark(&[], 1, 2));
        assert!(same_row_mark(
            &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Update, LockWait::Block)],
            1,
            2,
        ));
        assert!(same_row_mark(
            &[lock(1, LockStrength::Share, LockWait::NoWait), lock(2, LockStrength::Share, LockWait::NoWait)],
            1,
            2,
        ));
        assert!(!same_row_mark(
            &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Share, LockWait::Block)],
            1,
            2,
        ));
        assert!(!same_row_mark(
            &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Update, LockWait::NoWait)],
            1,
            2,
        ));
        assert!(!same_row_mark(&[lock(1, LockStrength::Update, LockWait::Block)], 1, 2));
    }

    #[test]
    fn sj_temp_idx1_prevents_over_elimination_like_pg18() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, IndexKeySpec, IndexSpec};
        use pgarbor_catalog::model::relation::Persistence;
        use pgarbor_catalog::model::IndexMethod;
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::BoundStatement;
        use pgarbor_types::{IoConfig, TypeId};

        let key = |name: &str| IndexKeySpec {
            column: Some(name.to_string()),
            expr: None,
            expr_func_name: None,
            expr_type: None,
            opclass: None,
            opclass_options: Vec::new(),
            collation: None,
            expr_collation: 0,
            descending: false,
            sort_written: false,
            nulls_first: None,
        };
        let make_env = |with_composite: bool| -> Result<pgarbor_catalog::CatalogEnv> {
            let (mut kv, env) = testing::bootstrapped()?;
            let spec = CreateTableSpec {
                namespace: 2200,
                name: "sj".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![
                    ColumnSpec::new("a", TypeId::INT4),
                    ColumnSpec::new("b", TypeId::INT4),
                    ColumnSpec::new("c", TypeId::INT4),
                ],
                constraints: vec![
                    ConstraintSpec::new(ConstraintSpecKind::Unique { columns: vec!["a".into()], include: Vec::new(), nulls_not_distinct: false }),
                    ConstraintSpec::new(ConstraintSpecKind::Unique { columns: vec!["c".into()], include: Vec::new(), nulls_not_distinct: false }),
                ],
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            let (_, env) = testing::run(&mut kv, &env, |t| {
                let table = t.create_table(&spec)?.expect("created table").table;
                if with_composite {
                    let idx = IndexSpec {
                        table,
                        name: Some("sj_temp_idx1".to_string()),
                        method: IndexMethod::Btree,
                        user_am: 0,
                        unique: true,
                        keys: vec![key("a"), key("b"), key("c")],
                        include: Vec::new(),
                        predicate: None,
                        options: Vec::new(),
                        nulls_not_distinct: false,
                        if_not_exists: false,
                        concurrently: false,
                        only: false,
                        tablespace: None,
                    };
                    t.create_index(&idx)?;
                }
                Ok(())
            })?;
            Ok(env)
        };

        let try_remove = |env: &pgarbor_catalog::CatalogEnv, sql: &str| -> Result<bool> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env,
                session: BindSession { database: "postgres".into() },
                io_config: IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
                return Err(pgarbor_common::PgError::internal("expected query"));
            };
            let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
            let pctx = crate::context::PlanContext {
                env,
                param_types: Vec::new(),
                param_values: None,
                options: crate::context::PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let mut st = PlannerState::new(&pctx);
            let mut pulled = Vec::new();
            Ok(remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.is_some())
        };

        let env_with = make_env(true)?;
        // Conflicting `a` values with composite unique index sj_temp_idx1(a, b, c) checked first: keep self-join.
        assert!(!try_remove(
            &env_with,
            "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
        )?);
        // Matching `a` and `c` values: eliminate self-join.
        assert!(try_remove(
            &env_with,
            "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND j1.a = 2 AND j1.c = 3 AND j2.a = 2 AND 3 = j2.c",
        )?);

        let env_without = make_env(false)?;
        // Without sj_temp_idx1, sj_c_key(c) is newest and matches c = 3 on both sides: eliminate self-join.
        assert!(try_remove(
            &env_without,
            "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
        )?);
        Ok(())
    }

    #[test]
    fn natural_self_join_preserves_lower_is_not_null_before_upper_qual() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
        use pgarbor_catalog::model::relation::Persistence;
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::BoundStatement;
        use pgarbor_types::{IoConfig, TypeId};

        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "sl".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![
                    ColumnSpec::new("a", TypeId::INT4),
                    ColumnSpec::new("b", TypeId::INT4),
                    ColumnSpec::new("c", TypeId::INT4),
                    ColumnSpec::new("bool_col", TypeId::BOOL),
                ],
                constraints: vec![ConstraintSpec::new(ConstraintSpecKind::Unique {
                    columns: vec!["a".into(), "b".into()],
                    include: Vec::new(),
                    nulls_not_distinct: false,
                })],
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            })?;
            Ok(())
        })?;

        let sql = "SELECT 1 AS c1 FROM sl sl1 LEFT JOIN (sl AS sl2 NATURAL JOIN sl AS sl3) ON sl2.bool_col LEFT JOIN sl AS sl4 ON sl2.bool_col";
        let raw = pgarbor_sql::parse_one(sql)?;
        let bctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
            return Err(pgarbor_common::PgError::internal("expected query"));
        };
        let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
        let pctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&pctx);
        let mut pulled = Vec::new();
        let rewritten = remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.expect("self join removed");
        // Navigate outer LeftJoin -> inner LeftJoin (sl1 LEFT JOIN sl3).
        let FromItem::Join(outer) = &rewritten.from[0] else { panic!("expected outer join") };
        let FromItem::Join(inner) = &outer.left else { panic!("expected inner join") };
        let quals = split_conjuncts(inner.quals.clone().expect("inner quals"));
        assert_eq!(quals.len(), 5, "expected 4 IS NOT NULL tests + bool_col, got {quals:?}");
        for (idx, expected_attnum) in [1i16, 2, 3, 4].into_iter().enumerate() {
            let ExprKind::NullTest(nt) = &quals[idx].kind else {
                panic!("qual {idx} should be NullTest, got {:?}", quals[idx]);
            };
            assert!(!nt.is_null);
            assert!(matches!(&nt.arg.kind, ExprKind::Column(c) if c.attnum == expected_attnum));
        }
        assert!(matches!(&quals[4].kind, ExprKind::Column(c) if c.attnum == 4));
        Ok(())
    }

    #[test]
    fn self_join_omits_synthesized_is_not_null_for_not_null_column_only_when_not_nullable() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
        use pgarbor_catalog::model::relation::Persistence;
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::BoundStatement;
        use pgarbor_types::{IoConfig, TypeId};

        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let mut y = ColumnSpec::new("y", TypeId::INT4);
            y.not_null = Some(None);
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "tbl_phv".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("x", TypeId::INT4), y],
                constraints: vec![ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
                    columns: vec!["y".into()],
                    include: Vec::new(),
                })],
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            })?;
            Ok(())
        })?;

        let run = |sql: &str| -> Result<BoundSelect> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env: &env,
                session: BindSession { database: "postgres".into() },
                io_config: IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
                return Err(pgarbor_common::PgError::internal("expected query"));
            };
            let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
            let pctx = crate::context::PlanContext {
                env: &env,
                param_types: Vec::new(),
                param_values: None,
                options: crate::context::PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let mut st = PlannerState::new(&pctx);
            let mut pulled = Vec::new();
            Ok(remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.expect("self join removed"))
        };

        let rewritten = run("SELECT 1 FROM tbl_phv t1 JOIN tbl_phv tl JOIN tbl_phv tr ON tr.y = tl.y ON true WHERE tl.x = t1.x % 2")?;
        let FromItem::Join(top) = &rewritten.from[0] else { panic!("expected join") };
        assert!(
            matches!(top.quals.as_ref().map(|q| &q.kind), None | Some(ExprKind::Const(pgarbor_types::Datum::Bool(true)))),
            "expected NOT NULL column join qual to be omitted, got {:?}",
            top.quals
        );

        // User-written `IS NOT NULL` is preserved.
        let explicit = run("SELECT 1 FROM tbl_phv tl JOIN tbl_phv tr ON tr.y = tl.y WHERE tr.y IS NOT NULL")?;
        assert!(explicit.where_.is_some(), "explicit IS NOT NULL must be kept");
        Ok(())
    }
}
