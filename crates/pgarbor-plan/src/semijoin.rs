//! `EXISTS`, `NOT EXISTS` and `IN` conditions become semijoins and antijoins (PG `pull_up_sublinks`).
//!
//! A conjunct of `WHERE` that asks whether a simple sub-query has a matching row is a join of the `FROM` clause with that
//! of the sub-query. Its range entries go behind those of the query around it, and its conditions become those of the
//! join. Conditions in it that ask the same of its own rows are treated alike.
use std::sync::Arc;

use pgarbor_common::Result;
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_query, walk_range};
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, BoundQuery, BoundSelect, DistinctSpec, ExprKind, FromItem, JoinItem, JoinKind, OpExpr, OutputColumn, QueryBody, RangeColumn, RangeEntry,
    RangeKind, SubLink,
    SubLinkKind,
};

use crate::context::PlannerState;
use crate::simplify::split_conjuncts;

/// The sub-query of a condition as an input of a join.
#[derive(Clone, Debug)]
pub(crate) struct PulledUp {
    /// `NOT EXISTS`.
    pub anti: bool,
    pub from: Vec<FromItem>,
    pub quals: Vec<BoundExpr>,
    /// Conditions of this kind on the rows of `from`.
    pub below: Vec<PulledUp>,
}

impl PulledUp {
    /// Its `FROM` items and conditions, and those below.
    pub fn collect(&self, from: &mut Vec<FromItem>, quals: &mut Vec<BoundExpr>) {
        from.extend(self.from.iter().cloned());
        quals.extend(self.quals.iter().cloned());
        for p in &self.below {
            p.collect(from, quals);
        }
    }
}

/// `sel` without the conditions that can be joins, but with their range entries, and what to join. `None` if there are
/// none. A condition of a join in the `FROM` clause becomes a join there.
pub(crate) fn pull_up(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<(BoundSelect, Vec<PulledUp>)>> {
    let has_link = |e: &BoundExpr| e.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_)));
    let where_ = sel.where_.as_ref().filter(|w| has_link(w));
    if !sel.has_sublinks || sel.from.is_empty() || where_.is_none() && !sel.from.iter().any(|item| asks(item, &has_link)) {
        return Ok(None);
    }
    let mut out = sel.clone();
    let mut changed = false;
    let mut from = Vec::with_capacity(sel.from.len());
    for item in std::mem::take(&mut out.from) {
        from.push(pull_in_joins(st, item, &mut out, &mut changed)?);
    }
    out.from = from;
    let (mut pulled, mut rest) = (Vec::new(), Vec::new());
    if let Some(where_) = where_ {
        let rels = rels_of(&out.from, &out.range_table);
        for q in split_conjuncts(where_.clone()) {
            match pull(st, &q, &rels, &mut out, &mut pulled)? {
                Some(p) => pulled.push(p),
                None => rest.push(q),
            }
        }
    }
    if pulled.is_empty() && !changed {
        return Ok(None);
    }
    if !pulled.is_empty() {
        out.where_ = conjunction(rest);
    }
    Ok(Some((out, pulled)))
}

/// Pull up `EXISTS` / `IN` sublinks inside `sel` directly into `sel.from` (PG `pull_up_sublinks`).
pub(crate) fn pull_up_into_from(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    let Some((mut out, pulled)) = pull_up(st, sel)? else { return Ok(None) };
    if !pulled.is_empty() {
        let join = |kind, left, right, quals| {
            FromItem::Join(Box::new(JoinItem { kind, left, right, quals, using: Vec::new(), using_alias: None, alias: None }))
        };
        if let Some(base) = out.from.into_iter().reduce(|a, b| join(JoinKind::Inner, a, b, None)) {
            out.from = vec![joined(base, pulled)];
        } else {
            out.from = Vec::new();
        }
    }
    Ok(Some(out))
}

/// Preprocess simple subqueries in `sel.range_table` with [`pull_up_into_from`] before
/// `pull_up::pull_up_subqueries` runs (matching PG `pull_up_simple_subquery` calling
/// `pull_up_sublinks(subroot)` so joins like `t1 JOIN LATERAL (t2 WHERE t2.a IN (... t1.a+t3.a ...))`
/// keep `t2 SEMI JOIN t3` nested under `t1`).
pub(crate) fn pull_up_subquery_sublinks(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    fn collect_nullable(item: &FromItem, nullable: bool, out: &mut Vec<u32>) {
        match item {
            FromItem::Range(rt) => {
                if nullable {
                    out.push(*rt);
                }
            }
            FromItem::Join(j) => {
                collect_nullable(&j.left, nullable || matches!(j.kind, JoinKind::Right | JoinKind::Full), out);
                collect_nullable(&j.right, nullable || matches!(j.kind, JoinKind::Left | JoinKind::Full), out);
            }
        }
    }
    let mut nullable = Vec::new();
    for item in &sel.from {
        collect_nullable(item, false, &mut nullable);
    }
    let mut out: Option<BoundSelect> = None;
    for idx in 0..sel.range_table.len() {
        let rt_index = idx as u32 + 1;
        let entry = &sel.range_table[idx];
        if !entry.lateral
            || nullable.contains(&rt_index)
            || entry.access.rls_wrapper
            || crate::row_marks::is_barrier(st, entry.access.view)
        {
            continue;
        }
        let RangeKind::Subquery { query } = &entry.kind else { continue };
        let QueryBody::Select(sub) = &query.body else { continue };
        let simple = query.ctes.is_empty()
            && query.locking.is_empty()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none()
            && !(sub.has_aggs || sub.has_windows || sub.has_target_srfs)
            && sub.windows.is_empty()
            && sub.having.is_none()
            && sub.group_by.exprs.is_empty()
            && sub.group_by.sets.is_none()
            && matches!(sub.distinct, DistinctSpec::None)
            && !sub.target_list.iter().any(|t| t.expr.contains_sublink());
        if !simple {
            continue;
        }
        let nested = pull_up_subquery_sublinks(st, sub)?;
        let cur_sub = nested.as_ref().unwrap_or(sub);
        let pulled = pull_up_into_from(st, cur_sub)?;
        if let Some(new_sub) = pulled.or(nested) {
            let next = out.get_or_insert_with(|| sel.clone());
            if let RangeKind::Subquery { query: q } = &mut next.range_table[idx].kind {
                *q = Box::new(BoundQuery { body: QueryBody::Select(Box::new(new_sub)), ..(**q).clone() });
            }
        }
    }
    Ok(out)
}

/// Whether a condition of a join below `item` has what `f` looks for.
fn asks(item: &FromItem, f: &dyn Fn(&BoundExpr) -> bool) -> bool {
    match item {
        FromItem::Range(_) => false,
        FromItem::Join(j) => j.quals.as_ref().is_some_and(f) || asks(&j.left, f) || asks(&j.right, f),
    }
}

/// The entries whose rows `items` give, with the merged sub-queries that all members are there of.
fn rels_of(items: &[FromItem], range_table: &[RangeEntry]) -> Vec<u32> {
    fn given(item: &FromItem, out: &mut Vec<u32>) {
        match item {
            FromItem::Range(rt) => out.push(*rt),
            FromItem::Join(j) => {
                given(&j.left, out);
                if !matches!(j.kind, JoinKind::Semi | JoinKind::Anti) {
                    given(&j.right, out);
                }
            }
        }
    }
    let mut rels = Vec::new();
    items.iter().for_each(|item| given(item, &mut rels));
    for (rt, entry) in (1u32..).zip(range_table) {
        if matches!(&entry.kind, RangeKind::Computed { members, .. } if !members.is_empty() && members.iter().all(|m| rels.contains(m))) {
            rels.push(rt);
        }
    }
    rels
}

/// `item` with the conditions of its joins that can be joins themselves. Those of an outer join are about the rows of the
/// side that it fills, those of a full join stay (PG `pull_up_sublinks_jointree_recurse`).
fn pull_in_joins(st: &mut PlannerState, item: FromItem, sel: &mut BoundSelect, changed: &mut bool) -> Result<FromItem> {
    pgarbor_common::stack::check()?;
    let FromItem::Join(mut j) = item else { return Ok(item) };
    j.left = pull_in_joins(st, j.left, sel, changed)?;
    j.right = pull_in_joins(st, j.right, sel, changed)?;
    let rels = match j.kind {
        JoinKind::Inner => rels_of(&[j.left.clone(), j.right.clone()], &sel.range_table),
        JoinKind::Left => rels_of(std::slice::from_ref(&j.right), &sel.range_table),
        JoinKind::Right => rels_of(std::slice::from_ref(&j.left), &sel.range_table),
        JoinKind::Full | JoinKind::Semi | JoinKind::Anti => return Ok(FromItem::Join(j)),
    };
    let (mut pulled, mut rest) = (Vec::new(), Vec::new());
    for q in j.quals.take().map(split_conjuncts).unwrap_or_default() {
        match pull(st, &q, &rels, sel, &mut pulled)? {
            Some(p) => pulled.push(p),
            None => rest.push(q),
        }
    }
    *changed |= !pulled.is_empty();
    j.quals = conjunction(rest);
    Ok(match j.kind {
        JoinKind::Left => {
            j.right = joined(j.right, pulled);
            FromItem::Join(j)
        }
        JoinKind::Right => {
            j.left = joined(j.left, pulled);
            FromItem::Join(j)
        }
        _ => joined(FromItem::Join(j), pulled),
    })
}

/// `x IN (SELECT ..)` as a join with the sub-query as it is (PG `convert_ANY_sublink_to_join`).
fn pull_whole(link: &SubLink, rels: &[u32], sel: &mut BoundSelect) -> Result<Option<PulledUp>> {
    let query = &link.subquery;
    if !query.locking.is_empty() {
        return Ok(None);
    }
    let rt = sel.range_table.len() as u32 + 1;
    let collations: Vec<u32> = match &query.body {
        QueryBody::Select(sub) => sub.target_list.iter().filter(|t| !t.junk).map(|t| t.expr.collation).collect(),
        _ => Vec::new(),
    };
    let column = |(i, c): (usize, &OutputColumn)| BoundExpr::column(0, rt, i as i16 + 1, c.ty).collated(collations.get(i).copied().unwrap_or(0));
    let targets: Vec<BoundExpr> = query.output.iter().enumerate().map(column).collect();
    let Some(tests) = equalities(link, &targets.iter().collect::<Vec<_>>()) else { return Ok(None) };
    if any_volatile(link.test.as_deref().into_iter())? {
        return Ok(None);
    }
    let (mut tested, mut known) = (false, true);
    if let Some(test) = &link.test {
        walk_expr(&mut test.clone(), 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind
                && c.levels_up == depth
            {
                tested = true;
                known &= rels.contains(&c.rt_index);
            }
            Ok(false)
        })?;
    }
    let mut refs = Outside::default();
    walk_query(&mut (**query).clone(), 0, &mut |e, depth| refs.note(e, depth))?;
    if !tested || !known || refs.stuck || refs.rels.iter().any(|r| !rels.contains(r)) {
        return Ok(None);
    }
    let columns = query.output.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() }).collect();
    sel.range_table.push(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new((**query).clone()) },
        alias: "ANY_subquery".into(),
        written_alias: true,
        columns,
        lateral: refs.any,
        visible: false,
        access: Default::default(),
    });
    Ok(Some(PulledUp { anti: false, from: vec![FromItem::Range(rt)], quals: tests, below: Vec::new() }))
}

/// The values that a sub-query gives.
fn targets_of(sub: &BoundSelect) -> Vec<&BoundExpr> {
    sub.target_list.iter().filter(|t| !t.junk).map(|t| &t.expr).collect()
}

/// `item` joined with each of `pulled`.
fn joined(item: FromItem, pulled: Vec<PulledUp>) -> FromItem {
    let join = |kind, left, right, quals| FromItem::Join(Box::new(JoinItem { kind, left, right, quals, using: Vec::new(), using_alias: None, alias: None }));
    pulled.into_iter().fold(item, |left, p| {
        let Some(right) = p.from.into_iter().reduce(|a, b| join(JoinKind::Inner, a, b, None)) else { return left };
        join(if p.anti { JoinKind::Anti } else { JoinKind::Semi }, left, joined(right, p.below), conjunction(p.quals))
    })
}

/// Whether one of `terms`, or of the sub-queries in them, is volatile.
fn any_volatile<'a>(terms: impl Iterator<Item = &'a BoundExpr>) -> Result<bool> {
    let mut found = false;
    for term in terms {
        walk_expr(&mut term.clone(), 0, &mut |e, _| {
            found |= e.is_volatile_around_sublinks();
            Ok(false)
        })?;
    }
    Ok(found)
}

pub(crate) fn conjunction(mut quals: Vec<BoundExpr>) -> Option<BoundExpr> {
    if quals.len() > 1 { Some(BoundExpr::and_all(quals)) } else { quals.pop() }
}

pub(crate) fn ranges_of(item: &FromItem, out: &mut Vec<u32>) {
    match item {
        FromItem::Range(rt) => out.push(*rt),
        FromItem::Join(j) => {
            ranges_of(&j.left, out);
            ranges_of(&j.right, out);
        }
    }
}

/// The join `q` stands for, with the range entries it needs added to `sel`. `rels` are the entries its other side has.
/// A condition inside an `EXISTS` or `IN` that reads only those entries is a join of that side, which goes to `beside`.
fn pull(st: &mut PlannerState, q: &BoundExpr, rels: &[u32], sel: &mut BoundSelect, beside: &mut Vec<PulledUp>) -> Result<Option<PulledUp>> {
    pgarbor_common::stack::check()?;
    let (anti, link) = match &q.kind {
        ExprKind::SubLink(link) => (false, link),
        ExprKind::Bool(b) if b.op == BoolOp::Not => match b.args.as_slice() {
            [BoundExpr { kind: ExprKind::SubLink(link), .. }] => (true, link),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    match link.kind {
        SubLinkKind::Exists => {}
        SubLinkKind::Any if !anti => {}
        _ => return Ok(None),
    }
    let exists = link.kind == SubLinkKind::Exists;
    let Some(sub) = simple(&link.subquery, exists) else {
        return if exists { Ok(None) } else { pull_whole(link, rels, sel) };
    };
    // `IN` keeps the sort of its sub-query, which runs what is volatile in it. A hashed sub-plan runs it once, as the
    // join of PostgreSQL does. A sub-plan that cannot be hashed would run it once per outer row, so that one is pulled up.
    if !exists && any_volatile(sub.target_list.iter().filter(|t| t.junk).map(|t| &t.expr))? && hashed(st.ctx.env, link, sub)? {
        return Ok(None);
    }
    let mut tests = Vec::new();
    if !exists {
        let Some(found) = equalities(link, &targets_of(sub)) else { return Ok(None) };
        tests = found;
    }
    let mut inner = sub.clone();
    let conditions: Vec<BoundExpr> = inner.where_.take().map(split_conjuncts).unwrap_or_default();
    if any_volatile(conditions.iter().chain(&tests))? {
        return Ok(None);
    }
    // Only the conditions may refer to the query around it. A sub-query that does not is computed once.
    let mut inner_refs = Outside::default();
    walk_range(&mut inner.range_table, 0, &mut |e, depth| inner_refs.note(e, depth))?;
    for item in &mut inner.from {
        walk_from(item, 0, &mut |e, depth| inner_refs.note(e, depth))?;
    }
    let mut ctes = false;
    note_ctes(&mut (*link.subquery).clone(), &mut ctes)?;
    // PG `convert_ANY_sublink_to_join`: allow a lateral `VALUES` list on the RHS of `IN` when all
    // outer references resolve to `rels` at the enclosing level.
    let lateral_values_volatile = if !exists && inner_refs.any {
        let mut volatile = false;
        let _ = walk_range(&mut inner.range_table.clone(), 0, &mut |e, _| {
            volatile |= e.is_volatile_around_sublinks();
            Ok(false)
        });
        volatile
    } else {
        false
    };
    let lateral_values_ok = !exists
        && inner_refs.any
        && !lateral_values_volatile
        && !inner_refs.further
        && !inner_refs.stuck
        && !ctes
        && !inner_refs.rels.is_empty()
        && inner_refs.rels.iter().all(|r| rels.contains(r))
        && !inner.range_table.is_empty()
        && inner.range_table.iter().all(|e| matches!(e.kind, RangeKind::Values { .. }));
    if (inner_refs.any && !lateral_values_ok) || inner_refs.further || inner_refs.stuck || ctes {
        return Ok(None);
    }
    let mut refs = Outside::default();
    for e in &conditions {
        walk_expr(&mut e.clone(), 0, &mut |e, depth| refs.note(e, depth))?;
    }
    if exists && !refs.any {
        return Ok(None);
    }
    // `IN` is about the query around it: its tested values must be. Its sub-query may refer there as well (PG
    // makes it `LATERAL`, and flattens a simple one into the join).
    for t in &tests {
        let ExprKind::Op(o) = &t.kind else { continue };
        if let Some(column) = o.args.get(1) {
            walk_expr(&mut column.clone(), 0, &mut |e, depth| refs.note(e, depth))?;
        }
    }
    if refs.stuck {
        return Ok(None);
    }
    let mut tested = exists;
    for t in &tests {
        let ExprKind::Op(o) = &t.kind else { continue };
        let Some(outer) = o.args.first() else { continue };
        walk_expr(&mut outer.clone(), 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind {
                if c.levels_up == depth {
                    refs.any = true;
                    tested = true;
                    refs.rels.push(c.rt_index);
                }
            }
            Ok(false)
        })?;
    }
    if !tested || !refs.any || refs.rels.iter().any(|r| !rels.contains(r)) {
        return Ok(None);
    }

    // Sub-queries in the FROM clause of this one are merged like those of any other, and joins found in its conditions.
    let merged = crate::pull_up::pull_up_subqueries(st, sub)?.filter(|merged| !merged.from.is_empty());
    let sub = merged.as_ref().unwrap_or(sub);
    let conditions: Vec<BoundExpr> = sub.where_.clone().map(split_conjuncts).unwrap_or_default();
    let tests = if exists { Vec::new() } else { equalities(link, &targets_of(sub)).unwrap_or_default() };
    let mut inner = sub.clone();
    let mut from = Vec::with_capacity(inner.from.len());
    for item in std::mem::take(&mut inner.from) {
        from.push(pull_in_joins(st, item, &mut inner, &mut false)?);
    }

    let added = sel.range_table.len() as u32;
    for entry in &mut inner.range_table {
        if let RangeKind::Computed { members, .. } = &mut entry.kind {
            members.iter_mut().for_each(|m| *m += added);
        }
    }
    // A term of the sub-query moves to the level around it, behind the entries that are there.
    let mut moved = |e: &mut BoundExpr, depth: u32| {
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up == depth {
                c.rt_index += added;
            } else if c.levels_up > depth {
                c.levels_up -= 1;
            }
        }
        Ok(false)
    };
    walk_range(&mut inner.range_table, 0, &mut moved)?;
    if lateral_values_ok {
        for entry in &mut inner.range_table {
            if matches!(entry.kind, RangeKind::Values { .. }) {
                entry.lateral = true;
            }
        }
    }
    for item in &mut from {
        walk_from(item, 0, &mut moved)?;
        shift_ranges(item, added);
    }
    let mut quals = conditions;
    for e in &mut quals {
        walk_expr(e, 0, &mut moved)?;
    }
    for t in tests {
        quals.push(match t.kind {
            ExprKind::Op(mut o) => {
                if let Some(target) = o.args.get_mut(1) {
                    walk_expr(target, 0, &mut moved)?;
                }
                BoundExpr { kind: ExprKind::Op(o), ty: t.ty, collation: t.collation }
            }
            kind => BoundExpr { kind, ty: t.ty, collation: t.collation },
        });
    }
    sel.range_table.append(&mut inner.range_table);

    let own = rels_of(&from, &sel.range_table);
    let (mut below, mut rest) = (Vec::new(), Vec::new());
    for q in quals {
        if let Some(p) = pull(st, &q, &own, sel, &mut below)? {
            below.push(p);
            continue;
        }
        // `EXISTS (.. AND c)` with `c` about the outer rows only is `c AND EXISTS (..)`; `NOT EXISTS` is not.
        match if anti { None } else { pull(st, &q, rels, sel, beside)? } {
            Some(p) => beside.push(p),
            None => rest.push(q),
        }
    }
    Ok(Some(PulledUp { anti, from, quals: rest, below }))
}

pub(crate) fn shift_ranges(item: &mut FromItem, by: u32) {
    match item {
        FromItem::Range(rt) => *rt += by,
        FromItem::Join(j) => {
            shift_ranges(&mut j.left, by);
            shift_ranges(&mut j.right, by);
        }
    }
}

/// What expressions read outside of their query.
#[derive(Default)]
struct Outside {
    any: bool,
    /// Range entries of the query around it.
    rels: Vec<u32>,
    /// Something of a query further out.
    further: bool,
    /// Something that belongs to a query level by its place.
    stuck: bool,
}

impl Outside {
    fn note(&mut self, e: &BoundExpr, depth: u32) -> Result<bool> {
        match &e.kind {
            ExprKind::Column(c) if c.levels_up == depth + 1 => {
                self.any = true;
                self.rels.push(c.rt_index);
            }
            ExprKind::Column(c) if c.levels_up > depth + 1 => self.further = true,
            ExprKind::Aggref(a) if a.levels_up > depth => self.stuck = true,
            ExprKind::Grouping(_) => self.stuck = true,
            _ => {}
        }
        Ok(false)
    }
}

/// The body of a sub-query whose rows are those of its `FROM` and `WHERE` clauses. With `exists` only whether there are
/// any matters (`simplify_EXISTS_query`).
fn simple(q: &BoundQuery, exists: bool) -> Option<&BoundSelect> {
    let QueryBody::Select(sel) = &q.body else { return None };
    let limited = |e: &Option<BoundExpr>| e.as_ref().is_some_and(|e| !(exists && keeps_a_row(e)));
    if !q.ctes.is_empty() || !q.locking.is_empty() || limited(&q.limit) || q.offset.is_some() {
        return None;
    }
    if sel.from.is_empty() || sel.has_aggs || sel.has_windows || sel.has_target_srfs || sel.having.is_some() || sel.group_by.sets.is_some() {
        return None;
    }
    if !exists && (!sel.group_by.exprs.is_empty() || !matches!(sel.distinct, DistinctSpec::None)) {
        return None;
    }
    Some(sel)
}

/// A `LIMIT` that leaves a row if there is one.
pub(crate) fn keeps_a_row(limit: &BoundExpr) -> bool {
    use pgarbor_types::Datum;
    match &limit.kind {
        // `LIMIT 1` is an integer widened to the type a limit has.
        ExprKind::Cast(cast) => keeps_a_row(&cast.arg),
        ExprKind::Const(Datum::Null) => true,
        ExprKind::Const(Datum::Int2(n)) => *n > 0,
        ExprKind::Const(Datum::Int4(n)) => *n > 0,
        ExprKind::Const(Datum::Int8(n)) => *n > 0,
        _ => false,
    }
}

/// The comparisons of `(a, b) op ANY (SELECT x, y ..)`: the first argument is a term of the query around the sub-query,
/// the second one of `targets`, what that gives.
fn equalities(link: &SubLink, targets: &[&BoundExpr]) -> Option<Vec<BoundExpr>> {
    let test = link.test.as_deref()?;
    let left: Vec<&BoundExpr> = match &test.kind {
        ExprKind::Row(r) if link.ops.len() > 1 => r.args.iter().collect(),
        _ => vec![test],
    };
    if left.len() != link.ops.len() || targets.len() != left.len() {
        return None;
    }
    // Rows are the same if all columns are. Other operators do not compare them column by column.
    if !link.eq_ops.is_empty() || (left.len() > 1 && link.ops.iter().any(|op| op.name != "=")) {
        return None;
    }
    let mut out = Vec::with_capacity(left.len());
    for ((a, b), op) in left.into_iter().zip(targets.iter().copied()).zip(&link.ops) {
        let args = vec![a.clone(), b.clone()];
        out.push(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: op.clone(), args })), pgarbor_types::TypeId::BOOL));
    }
    Some(out)
}

/// Whether the sub-plan of `link` is one that looks its test value up in a hash table.
fn hashed(env: &pgarbor_catalog::CatalogEnv, link: &SubLink, sub: &BoundSelect) -> Result<bool> {
    let mut columns = sub.target_list.iter().filter(|t| !t.junk);
    let (Some(test), [op], Some(column), None) = (link.test.as_deref(), link.ops.as_slice(), columns.next(), columns.next()) else {
        return Ok(false);
    };
    Ok(op.name == "=" && crate::subplan::hashes(env, test.ty, column.expr.ty)?)
}

/// Whether a WITH query is read in `q` or below. Its scope is found by the nesting of the query that reads it.
fn note_ctes(q: &mut BoundQuery, found: &mut bool) -> Result<()> {
    match &mut q.body {
        QueryBody::Select(s) => {
            for entry in &mut s.range_table {
                match &mut entry.kind {
                    RangeKind::Cte { recursive_self: true, .. } => *found = true,
                    RangeKind::Subquery { query } => note_ctes(query, found)?,
                    _ => {}
                }
            }
        }
        // Both operands of a set operation read the outer WITH the same way.
        QueryBody::SetOp(op) => {
            note_ctes(&mut op.left, found)?;
            note_ctes(&mut op.right, found)?;
        }
        QueryBody::Values(_) => {}
    }
    let mut below: Vec<Arc<BoundQuery>> = Vec::new();
    walk_query(q, 0, &mut |e, _| {
        if let ExprKind::SubLink(link) = &e.kind {
            below.push(Arc::clone(&link.subquery));
        }
        Ok(false)
    })?;
    for q in below {
        note_ctes(&mut (*q).clone(), found)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{OutputColumn, TargetEntry};
    use pgarbor_types::TypeId;

    #[test]
    fn pull_up_subquery_sublinks_keeps_semi_join_inside_lateral_subquery() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
        let int_col = |name: &str| RangeColumn { name: name.into(), ty: TypeId::INT4, dropped: false, mark: Default::default() };
        let t1_a_in_t3 = BoundExpr::column(2, 1, 1, TypeId::INT4);
        let t3_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let add_op = pgarbor_sql::ir::OpRef { op: 551, proc: 177, name: "+".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 };
        let eq_op = pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 };
        let t3_target = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: add_op, args: vec![t1_a_in_t3, t3_a] })), TypeId::INT4);
        let rel_kind = |alias: &str| RangeKind::Relation {
            oid: 99999,
            schema: "pg_temp".into(),
            name: alias.into(),
            rel_kind: pgarbor_catalog::model::RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        };
        let t3_query = BoundQuery {
            body: QueryBody::Select(Box::new(BoundSelect {
                range_table: vec![RangeEntry {
                    kind: rel_kind("tbl_rs"),
                    alias: "t3".into(),
                    written_alias: true,
                    columns: vec![int_col("a")],
                    lateral: false,
                    visible: true,
                    access: Default::default(),
                }],
                from: vec![FromItem::Range(1)],
                where_: None,
                target_list: vec![TargetEntry { expr: t3_target, name: "?column?".into(), junk: false, origin: None }],
                group_by: Default::default(),
                having: None,
                distinct: DistinctSpec::None,
                windows: Vec::new(),
                has_aggs: false,
                has_windows: false,
                has_target_srfs: false,
                has_sublinks: false,
            })),
            ctes: Vec::new(),
            output: vec![OutputColumn { name: "?column?".into(), ty: TypeId::INT4, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let t2_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let sublink = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Any,
                test: Some(Box::new(t2_a)),
                ops: vec![eq_op],
                eq_ops: Vec::new(),
                subquery: Arc::new(t3_query),
            })),
            TypeId::BOOL,
        );
        let t2_query = BoundQuery {
            body: QueryBody::Select(Box::new(BoundSelect {
                range_table: vec![RangeEntry {
                    kind: rel_kind("tbl_rs"),
                    alias: "t2".into(),
                    written_alias: true,
                    columns: vec![int_col("a")],
                    lateral: false,
                    visible: true,
                    access: Default::default(),
                }],
                from: vec![FromItem::Range(1)],
                where_: Some(sublink),
                target_list: vec![TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None }],
                group_by: Default::default(),
                having: None,
                distinct: DistinctSpec::None,
                windows: Vec::new(),
                has_aggs: false,
                has_windows: false,
                has_target_srfs: false,
                has_sublinks: true,
            })),
            ctes: Vec::new(),
            output: vec![OutputColumn { name: "a".into(), ty: TypeId::INT4, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let outer = BoundSelect {
            range_table: vec![
                RangeEntry {
                    kind: rel_kind("tbl_rs"),
                    alias: "t1".into(),
                    written_alias: true,
                    columns: vec![int_col("a")],
                    lateral: false,
                    visible: true,
                    access: Default::default(),
                },
                RangeEntry {
                    kind: RangeKind::Subquery { query: Box::new(t2_query) },
                    alias: "unnamed_subquery".into(),
                    written_alias: false,
                    columns: vec![int_col("a")],
                    lateral: true,
                    visible: true,
                    access: Default::default(),
                },
            ],
            from: vec![FromItem::Join(Box::new(JoinItem {
                kind: JoinKind::Inner,
                left: FromItem::Range(1),
                right: FromItem::Range(2),
                quals: Some(BoundExpr::bool_const(true)),
                using: Vec::new(),
                using_alias: None,
                alias: None,
            }))],
            where_: None,
            target_list: vec![TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None }],
            group_by: Default::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        };
        let rewritten = pull_up_subquery_sublinks(&mut st, &outer)?.expect("subquery sublink pulled up");
        let RangeKind::Subquery { query } = &rewritten.range_table[1].kind else { unreachable!() };
        let QueryBody::Select(sub) = &query.body else { unreachable!() };
        assert!(sub.where_.is_none());
        let [FromItem::Join(j)] = sub.from.as_slice() else { panic!("expected Semi Join in subquery FROM: {:?}", sub.from) };
        assert_eq!(j.kind, JoinKind::Semi);
        Ok(())
    }
}
