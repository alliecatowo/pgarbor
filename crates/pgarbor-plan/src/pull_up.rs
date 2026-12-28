//! Simple sub-queries of a `FROM` clause become part of the query around them (PG `pull_up_subqueries` in
//! `src/backend/optimizer/prep/prepjointree.c`). Ported under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! `SELECT x + 1 FROM (SELECT a AS x FROM t WHERE b) s` is planned as `SELECT a + 1 FROM t WHERE b`: the range entries of
//! the sub-query go behind those of the query, its `FROM` items take the place of the sub-query, its conditions join
//! those above, and what read a column of it reads the expression behind that column. The entry of the sub-query stays in
//! the range table, where nothing refers to it, as in PostgreSQL. The same is done for a `VALUES` list of one row,
//! and for `MERGE` sources via [`pull_up_merge`].
//!
//! Above an outer join that can make the columns of the sub-query NULL, an expression that would not turn NULL by itself
//! stays the column it was, a name for the value computed below the join; so does what grouping sets make NULL one by one
//! ([`crate::placeholder`], PG `PlaceHolderVar`).
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use pgarbor_sql::ir::{
    BoundExpr, BoundMerge, BoundQuery, BoundSelect, DistinctSpec, ExprKind, FromItem, JoinItem, JoinKind, MergeActionKind,
    MergeMatchKind, QueryBody, RangeEntry, RangeKind, RowExpr, TargetEntry,
};

use crate::context::PlannerState;
use crate::placeholder::{has_nonstrict, members_of, nulled_within, Origins};
use crate::semijoin::{conjunction, ranges_of, shift_ranges};
use crate::simplify::split_conjuncts;

/// Where a range entry stands in the `FROM` clause.
#[derive(Clone, Default)]
struct Place {
    rt: u32,
    /// Some join between it and the top is an outer one.
    joined: bool,
    /// It is below a `FULL JOIN`, which cannot take conditions on one of its sides.
    full: bool,
    /// The entries below the lowest outer join around it.
    within: Vec<u32>,
}

fn places(item: &FromItem, at: &Place, out: &mut Vec<Place>) {
    match item {
        FromItem::Range(rt) => out.push(Place { rt: *rt, ..at.clone() }),
        FromItem::Join(j) => {
            let mut below = at.clone();
            if j.kind != JoinKind::Inner {
                below.joined = true;
                below.within.clear();
                ranges_of(item, &mut below.within);
                below.full |= j.kind == JoinKind::Full;
            }
            places(&j.left, &below, out);
            places(&j.right, &below, out);
        }
    }
}

/// `sel` with the simple sub-queries of its `FROM` clause merged into it, `None` if there are none.
pub(crate) fn pull_up_subqueries(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    pull_up_subqueries_except(st, sel, None)
}

/// Like [`pull_up_subqueries`], leaving range entry `skip_rt` untouched (used by [`pull_up_merge`] so a
/// trigger-updatable view target is never pulled up as if it were a source subquery).
fn pull_up_subqueries_except(st: &mut PlannerState, sel: &BoundSelect, skip_rt: Option<u32>) -> Result<Option<BoundSelect>> {
    // `pull_up_merge` restores a bare one-row source if an INNER-joined FROM-less source vanishes
    // completely, so leaving `keep_one_row = false` avoids a spurious `Nested Loop -> Result` when
    // a FROM-less subquery is INNER-joined to another source relation.
    pull_up_subqueries_filtered(st, sel, false, |rt, _| skip_rt != Some(rt))
}

/// Pull up simple table-less subqueries (e.g. `(SELECT 1 AS x)`) in a query with locking clauses,
/// leaving all range entries that carry table locks or read base tables untouched.
pub(crate) fn pull_up_tableless_subqueries(
    st: &mut PlannerState,
    sel: &BoundSelect,
    locked_rts: &[u32],
) -> Result<Option<BoundSelect>> {
    pull_up_subqueries_filtered(st, sel, false, |rt, entry| {
        if locked_rts.contains(&rt) {
            return false;
        }
        let RangeKind::Subquery { query } = &entry.kind else { return false };
        subquery_reads_no_table(query)
    })
}

fn subquery_reads_no_table(query: &BoundQuery) -> bool {
    let Some(sel) = simple_select(query) else { return false };
    sel.range_table.iter().all(|e| match &e.kind {
        RangeKind::Relation { .. } => false,
        RangeKind::Subquery { query } => subquery_reads_no_table(query),
        _ => true,
    })
}

fn pull_up_subqueries_filtered(
    st: &mut PlannerState,
    sel: &BoundSelect,
    keep_one_row: bool,
    allow: impl Fn(u32, &RangeEntry) -> bool,
) -> Result<Option<BoundSelect>> {
    pgarbor_common::stack::check()?;
    let mut out: Option<BoundSelect> = None;
    let mut lifted_sel = sel.clone();
    if lift_join_whole_rows(&mut lifted_sel)? {
        out = Some(lifted_sel);
    }
    let candidate = |e: &RangeEntry| matches!(&e.kind, RangeKind::Subquery { .. } | RangeKind::Values { .. } | RangeKind::Function { .. });
    if !out.as_ref().unwrap_or(sel).range_table.iter().any(candidate) {
        return Ok(out);
    }
    let mut found = Vec::new();
    out.as_ref().unwrap_or(sel).from.iter().for_each(|item| places(item, &Place::default(), &mut found));
    for place in found {
        let Some(entry) = (place.rt as usize).checked_sub(1).and_then(|i| out.as_ref().unwrap_or(sel).range_table.get(i)) else {
            return Err(PgError::internal("FROM item without a range table entry"));
        };
        let entry = entry.clone();
        if !allow(place.rt, &entry) {
            continue;
        }
        let Some(part) = simple_part(st, &entry)? else { continue };
        let target = out.as_ref().unwrap_or(sel);
        if !can_replace(target, &entry, &part, &place)? {
            continue;
        }
        if let Some(view) = entry.access.view {
            let (select_cols, check_as) = (entry.access.select_cols.clone(), entry.access.check_as);
            // PG checks the view before the underlying relations it pulls up.
            st.unscanned.push(pgarbor_sql::ir::RulePrivilege {
                table: view,
                mode: pgarbor_catalog::model::acl_mode::SELECT,
                columns: select_cols.clone(),
                check_as,
            });
            st.view_access.push(crate::plan::ViewAccess { view, select_cols, check_as });
        }
        crate::unscanned::require_lock(st, &entry);
        for output in &part.outputs {
            output.any(&mut |e| {
                if matches!(e.kind, ExprKind::SubLink(_)) {
                    st.pulled_sublinks.push(e.clone());
                }
                false
            });
        }
        merge(st.ctx, out.get_or_insert_with(|| sel.clone()), part, &place, keep_one_row)?;
    }
    if let Some(out) = &out {
        let reads = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::Column(_)));
        for &i in &sel.group_by.exprs {
            if let (Some(before), Some(after)) = (sel.target_list.get(i), out.target_list.get(i)) {
                if reads(&before.expr) && !reads(&after.expr) {
                    st.pulled_grouping_keys.push(after.expr.clone());
                }
            }
        }
    }
    Ok(out)
}

/// What takes the place of an entry: its terms are those of a sub-query one level down, or (`same_level`) of the query
/// itself.
struct Part {
    sel: BoundSelect,
    outputs: Vec<BoundExpr>,
    same_level: bool,
}

/// The rows of `entry` as `FROM` items, conditions and expressions (PG `is_simple_subquery`, `is_simple_values`).
fn simple_part(st: &mut PlannerState, entry: &RangeEntry) -> Result<Option<Part>> {
    let part = match &entry.kind {
        RangeKind::Values { values } => {
            let [row] = values.rows.as_slice() else { return Ok(None) };
            Part { sel: BoundSelect::empty(), outputs: row.clone(), same_level: true }
        }
        RangeKind::Subquery { query } => {
            if entry.access.rls_wrapper || crate::row_marks::is_barrier(st, entry.access.view) {
                return Ok(None);
            }
            let Some(sub) = simple_select(query) else { return Ok(None) };
            let sublinked = if sub.has_sublinks {
                crate::semijoin::pull_up_into_from(st, sub)?
            } else {
                None
            };
            let sub = sublinked.as_ref().unwrap_or(sub);
            let mut sub = match pull_up_subqueries(st, sub)? {
                Some(pulled) => pulled,
                None => sub.clone(),
            };
            let outputs = std::mem::take(&mut sub.target_list).into_iter().filter(|t| !t.junk).map(|t| t.expr).collect();
            Part { sel: sub, outputs, same_level: false }
        }
        // PG `pull_up_constant_function`: a scalar function that folds to a constant is that constant.
        RangeKind::Function { funcs, with_ordinality: false } => {
            let [only] = funcs.as_slice() else { return Ok(None) };
            if only.columns.len() != 1 {
                return Ok(None);
            }
            let folded = crate::simplify::simplify_expr(st, only.expr.clone())?;
            if !matches!(folded.kind, ExprKind::Const(_)) {
                return Ok(None);
            }
            Part { sel: BoundSelect::empty(), outputs: vec![folded], same_level: true }
        }
        _ => return Ok(None),
    };
    let fits = part.outputs.len() == entry.columns.len()
        && part.outputs.iter().zip(&entry.columns).all(|(e, c)| e.ty.oid == c.ty.oid && !crate::cte::calls_volatile(e) && !e.contains_srf());
    Ok(fits.then_some(part))
}

fn simple_select(q: &BoundQuery) -> Option<&BoundSelect> {
    let QueryBody::Select(sel) = &q.body else { return None };
    let plain = q.ctes.is_empty()
        && q.locking.is_empty()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs)
        && sel.windows.is_empty()
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, DistinctSpec::None);
    plain.then_some(sel.as_ref())
}

/// Whether nothing in the query stands against `part` in the place of `entry`.
fn can_replace(sel: &BoundSelect, entry: &RangeEntry, part: &Part, place: &Place) -> Result<bool> {
    if !part.same_level {
        let mut outside = Vec::new();
        let mut fixed = false;
        let mut note = |e: &mut BoundExpr, depth: u32| {
            match &e.kind {
                ExprKind::Column(c) if c.levels_up == depth + 1 => outside.push(c.rt_index),
                // These belong to a query level by their place.
                ExprKind::Aggref(a) if a.levels_up > depth => fixed = true,
                ExprKind::Grouping(_) => fixed = true,
                _ => {}
            }
            Ok(false)
        };
        let mut sub = part.sel.clone();
        walk_select(&mut sub, 0, &mut note)?;
        if part.sel.from.iter().try_fold(false, |found, item| Ok::<_, PgError>(found || outer_join_reads_outside(item, false)?))? {
            return Ok(false);
        }
        for e in &part.outputs {
            walk_expr(&mut e.clone(), 0, &mut note)?;
        }
        if fixed || place.joined && outside.iter().any(|rt| !place.within.contains(rt)) {
            return Ok(false);
        }
    }
    // `GROUPING` in a sub-query names a grouping expression from levels further in, which is found by the column it is
    // written as; anything else that took its place would not be recognized there.
    let named = sel.group_by.sets.is_some()
        || part.outputs.iter().all(|e| is_own_column(e) || matches!(e.kind, ExprKind::SubLink(_)));
    // System columns stay with the entry.
    let mut refused = false;
    walk_select(&mut sel.clone(), 0, &mut |e, depth| {
        refused |= depth > 0 && !named && matches!(&e.kind, ExprKind::Grouping(_));
        refused |= matches!(&e.kind, ExprKind::Column(c)
            if c.levels_up == depth && c.rt_index == place.rt && (c.attnum < 0 || c.attnum as usize > entry.columns.len()));
        Ok(false)
    })?;
    Ok(!refused)
}

fn is_own_column(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0)
}

/// Which columns of a sub-query stay names of values where an outer join can make them NULL (`nulled`), or anywhere
/// (`always`), by position (PG `pullup_replace_vars_callback`).
struct Named {
    nulled: Vec<bool>,
    always: Vec<bool>,
}

fn follows_rt(sel: &BoundSelect, origins: &Origins, members: &[u32], rt: u32, rel: u32, depth: usize) -> bool {
    if members.contains(&rel) || origins.follows(rel, rt) {
        return true;
    }
    if depth >= 32 {
        return false;
    }
    let Some(entry) = rel.checked_sub(1).and_then(|i| sel.range_table.get(i as usize)) else {
        return false;
    };
    match &entry.kind {
        RangeKind::Computed { members: ph_members, .. } if !ph_members.is_empty() => {
            ph_members.iter().all(|m| follows_rt(sel, origins, members, rt, *m, depth + 1))
        }
        _ => false,
    }
}

fn named(sel: &BoundSelect, rt: u32, outputs: &[BoundExpr], members: &[u32]) -> Named {
    // PostgreSQL keeps apart what grouping sets make NULL one by one, whether or not it is the same expression.
    let sets = sel.group_by.sets.is_some();
    let repeated = |i: usize| outputs.iter().enumerate().any(|(k, e)| k != i && *e == outputs[i]);
    let always = (0..outputs.len()).map(|i| sets && (!is_own_column(&outputs[i]) || repeated(i))).collect();
    let origins = Origins::of(&sel.from);
    // An outer join that makes the columns of the sub-query NULL makes these NULL, too.
    // A `RangeKind::Computed` entry (PlaceHolderVar) is absent from `sel.from`, so inspect its
    // `members` (PG `pullup_replace_vars_callback` checks `phrels` nullingrels).
    let follows = |c: &pgarbor_sql::ir::ColumnRef| follows_rt(sel, &origins, members, rt, c.rt_index, 0);
    let nulled = outputs.iter().map(|e| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => !follows(c),
        _ => {
            let mut read = Vec::new();
            e.collect_columns(0, &mut read);
            !read.iter().any(follows) || has_nonstrict(e)
        }
    });
    Named { nulled: nulled.collect(), always }
}

/// How the columns of an entry stand at a reference to them.
#[derive(Clone, Copy, PartialEq)]
enum Seen {
    Plain,
    /// An outer join can have made them NULL, or they are in the condition of a full join, where the name is what tells
    /// which side an expression belongs to after it has been simplified (PG `REPLACE_WRAP_VARFREE`).
    Nulled,
}

fn seen(nulled: bool) -> Seen {
    if nulled { Seen::Nulled } else { Seen::Plain }
}

/// The references to one entry in a query.
struct References<'f> {
    rt: u32,
    /// What is called for each, with the number of query levels around it.
    f: &'f mut dyn FnMut(&mut BoundExpr, u32, Seen) -> Result<bool>,
    /// Optional callback for an implicit `Cast` wrapping a direct column reference to `self.rt`.
    cast_f: Option<&'f mut dyn FnMut(&mut BoundExpr, u32, Seen) -> Result<bool>>,
}

impl References<'_> {
    fn visit(&mut self, e: &mut BoundExpr, depth: u32, at: Seen) -> Result<bool> {
        if let ExprKind::Grouping(g) = &mut e.kind {
            if g.levels_up == depth {
                for expr in &mut g.exprs {
                    walk_expr(expr, 0, &mut |inner, d| self.visit(inner, d, at))?;
                }
            }
            return Ok(false);
        }
        if let Some(cast_f) = self.cast_f.as_deref_mut()
            && let ExprKind::Cast(cast) = &e.kind
            && cast.form == pgarbor_sql::ir::CoercionForm::Implicit
            && let ExprKind::Column(c) = &cast.arg.kind
            && c.levels_up == depth
            && c.rt_index == self.rt
            && cast_f(e, depth, at)?
        {
            return Ok(true);
        }
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != self.rt {
            return Ok(false);
        }
        (self.f)(e, depth, at)
    }

    fn select(&mut self, sel: &mut BoundSelect) -> Result<()> {
        let mut from = std::mem::take(&mut sel.from);
        let above = from.iter().find_map(|item| nulled_within(item, self.rt)).unwrap_or(false);
        let mut entries = std::collections::HashMap::new();
        for item in &mut from {
            self.item(item, above, &mut entries)?;
        }
        let mut range_table = std::mem::take(&mut sel.range_table);
        for (rt, entry) in (1u32..).zip(&mut range_table) {
            let nulled = match &entry.kind {
                RangeKind::Computed { members, .. } if !members.is_empty() => {
                    members.iter().any(|m| entries.get(m).copied().unwrap_or(above))
                }
                _ => entries.get(&rt).copied().unwrap_or(above),
            };
            walk_range(std::slice::from_mut(entry), 0, &mut |e, depth| self.visit(e, depth, seen(nulled)))?;
        }
        walk_select(sel, 0, &mut |e, depth| self.visit(e, depth, seen(above)))?;
        (sel.from, sel.range_table) = (from, range_table);
        Ok(())
    }

    /// The `ON` conditions of `item`. `around` holds for a part of the `FROM` clause that the entry is not in; `entries`
    /// gets what holds for the range entries.
    fn item(&mut self, item: &mut FromItem, around: bool, entries: &mut std::collections::HashMap<u32, bool>) -> Result<()> {
        pgarbor_common::stack::check()?;
        match item {
            FromItem::Range(rt) => {
                entries.insert(*rt, around);
            }
            FromItem::Join(j) => {
                let below = nulled_within(&j.left, self.rt).or_else(|| nulled_within(&j.right, self.rt)).unwrap_or(around);
                if let Some(q) = &mut j.quals {
                    let at = seen(below || j.kind == JoinKind::Full);
                    walk_expr(q, 0, &mut |e, depth| self.visit(e, depth, at))?;
                }
                self.item(&mut j.left, below, entries)?;
                self.item(&mut j.right, below, entries)?;
            }
        }
        Ok(())
    }
}

/// Pull up simple subqueries, single-row `VALUES`, and constant functions in a `MERGE` statement's source
/// (PG `transform_MERGE_to_join` + `pull_up_subqueries` + `perform_pullup_replace_vars`).
///
/// The target relation (`m.target_rt`) is never pulled up. When `WHEN NOT MATCHED BY SOURCE` is present,
/// the source sits on the nullable side of a `LEFT` or `FULL` join so non-strict / var-free expressions
/// from the pulled-up source are wrapped in `RangeKind::Computed` (`PlaceHolderVar`).
///
/// Note: callers that accept `RangeKind::Computed` with non-empty `exprs` must call
/// `crate::placeholder::register(st, &merge.range_table)?` before planning the join.
#[allow(dead_code)]
pub(crate) fn pull_up_merge(st: &mut PlannerState, m: &BoundMerge) -> Result<Option<BoundMerge>> {
    let by_source = m.whens.iter().any(|w| w.match_kind == MergeMatchKind::NotMatchedBySource);
    let by_target = m.whens.iter().any(|w| w.match_kind == MergeMatchKind::NotMatchedByTarget);
    let target_item = FromItem::Range(m.target_rt);
    // Match the exact join shape used by `build_merge.rs`.
    let (join_kind, left, right) = match (by_source, by_target) {
        (false, false) => (JoinKind::Inner, target_item, m.source.clone()),
        (true, false) => (JoinKind::Left, target_item, m.source.clone()),
        (false, true) => (JoinKind::Left, m.source.clone(), target_item),
        (true, true) => (JoinKind::Full, target_item, m.source.clone()),
    };
    let mut sel = BoundSelect::empty();
    sel.range_table = m.range_table.clone();
    sel.from = vec![FromItem::Join(Box::new(JoinItem {
        kind: join_kind,
        left,
        right,
        quals: Some(m.join_condition.clone()),
        using: Vec::new(),
        using_alias: None,
        alias: None,
    }))];

    // Collect every expression outside the jointree so `perform_pullup_replace_vars` rewrites them consistently.
    let mut target_list = Vec::new();
    let push_expr = |list: &mut Vec<TargetEntry>, expr: BoundExpr| {
        list.push(TargetEntry { expr, name: String::new(), junk: false, origin: None });
    };
    // Keep a copy of `join_condition` so non-matched-by-source recheck stays in sync with the join qual.
    push_expr(&mut target_list, m.join_condition.clone());
    for w in &m.whens {
        if let Some(cond) = &w.condition {
            push_expr(&mut target_list, cond.clone());
        }
        match &w.action {
            MergeActionKind::Update { assignments } => {
                for a in assignments {
                    push_expr(&mut target_list, a.value.clone());
                }
            }
            MergeActionKind::Insert { values, .. } => {
                for v in values {
                    push_expr(&mut target_list, v.clone());
                }
            }
            MergeActionKind::Delete | MergeActionKind::DoNothing => {}
        }
    }
    for t in &m.returning {
        push_expr(&mut target_list, t.expr.clone());
    }
    sel.target_list = target_list;

    let Some(mut pulled) = pull_up_subqueries_except(st, &sel, Some(m.target_rt))? else {
        return Ok(None);
    };

    let mut exprs = std::mem::take(&mut pulled.target_list).into_iter().map(|t| t.expr);
    let mut next_expr = || exprs.next().ok_or_else(|| PgError::internal("MERGE pull-up expression count mismatch"));

    let mut out = m.clone();
    out.join_condition = next_expr()?;
    for w in &mut out.whens {
        if w.condition.is_some() {
            w.condition = Some(next_expr()?);
        }
        match &mut w.action {
            MergeActionKind::Update { assignments } => {
                for a in assignments {
                    a.value = next_expr()?;
                }
            }
            MergeActionKind::Insert { values, .. } => {
                for v in values {
                    *v = next_expr()?;
                }
            }
            MergeActionKind::Delete | MergeActionKind::DoNothing => {}
        }
    }
    for t in &mut out.returning {
        t.expr = next_expr()?;
    }

    match pulled.from.as_slice() {
        [FromItem::Join(j)] => {
            // BoundMerge has no top-level WHERE above the join; if a qual escaped (e.g., from a filtered source on
            // the preserved side of source LEFT JOIN target), leave the source un-pulled.
            if pulled.where_.is_some() {
                return Ok(None);
            }
            out.source = if !by_source && by_target { j.left.clone() } else { j.right.clone() };
            if let Some(q) = &j.quals {
                out.join_condition = q.clone();
            }
        }
        [FromItem::Range(r)] if *r == m.target_rt && !by_source && !by_target => {
            // Single-row VALUES / constant function / FROM-less subquery vanished on an INNER join:
            // keep a bare one-row source so `build_merge.rs` still gets a source row and marker.
            // Any quals moved to `pulled.where_` by `put` become `out.join_condition` (preserving INNER semantics).
            if let Some(w) = pulled.where_.take() {
                out.join_condition = w;
            }
            let rt = one_row(&mut pulled);
            out.source = FromItem::Range(rt);
        }
        _ => return Ok(None),
    }
    out.range_table = pulled.range_table;
    Ok(Some(out))
}
/// Put `part` in the place of a range entry of `sel`.
fn merge(ctx: &crate::context::PlanContext, sel: &mut BoundSelect, part: Part, place: &Place, keep_one_row: bool) -> Result<()> {
    let rt = place.rt;
    let Part { sel: mut sub, mut outputs, same_level } = part;
    if !same_level {
        let added = sel.range_table.len() as u32;
        for entry in &mut sub.range_table {
            entry.lateral |= reads_outside(entry)?;
            if let RangeKind::Computed { members, .. } = &mut entry.kind {
                members.iter_mut().for_each(|m| *m += added);
            }
        }
        let mut moved = |e: &mut BoundExpr, depth: u32| {
            match &mut e.kind {
                ExprKind::Column(c) => {
                    if c.levels_up == depth {
                        c.rt_index += added;
                    } else if c.levels_up > depth {
                        c.levels_up -= 1;
                    }
                }
                ExprKind::SqlValue(pgarbor_sql::ir::SqlValueOp::LostColumn { rt_index, levels_up, .. }) => {
                    if *levels_up == depth {
                        *rt_index += added;
                    } else if *levels_up > depth {
                        *levels_up -= 1;
                    }
                }
                _ => {}
            }
            Ok(false)
        };
        walk_range(&mut sub.range_table, 0, &mut moved)?;
        for item in &mut sub.from {
            walk_from(item, 0, &mut moved)?;
            shift_ranges(item, added);
        }
        for e in outputs.iter_mut().chain(&mut sub.where_) {
            walk_expr(e, 0, &mut moved)?;
        }
        sel.range_table.append(&mut sub.range_table);
        sel.has_sublinks |= sub.has_sublinks;
    }
    let mut members = members_of(&sub.from);
    let entry = sel.range_table.get_mut(rt as usize - 1).ok_or_else(|| PgError::internal("FROM item without a range table entry"))?;
    let names: Vec<String> = entry.columns.iter().map(|c| c.name.clone()).collect();
    let was_lateral = entry.lateral;
    entry.kind = RangeKind::Computed { exprs: Vec::new(), members: members.clone() };
    entry.lateral = false;
    let by_name = named(sel, rt, &outputs, &members);
    let mut computed: Vec<(i16, BoundExpr)> = Vec::new();
    let mut cast_computed: Vec<(i16, BoundExpr)> = Vec::new();
    let mut cast_replace = |e: &mut BoundExpr, depth: u32, at: Seen| -> Result<bool> {
        let ExprKind::Cast(cast) = &e.kind else { return Ok(false) };
        let ExprKind::Column(c) = &cast.arg.kind else { return Ok(false) };
        let Some(idx) = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1)) else { return Ok(false) };
        let Some(output) = outputs.get(idx) else { return Ok(false) };
        if !matches!(output.kind, ExprKind::Const(_)) {
            return Ok(false);
        }
        let stays = match at {
            Seen::Plain => false,
            Seen::Nulled => by_name.nulled[idx],
        } || by_name.always[idx];
        if !stays {
            return Ok(false);
        }
        let cast_expr = BoundExpr {
            collation: e.collation,
            ..BoundExpr::new(
                ExprKind::Cast(Box::new(pgarbor_sql::ir::CastExpr {
                    arg: output.clone(),
                    plan: cast.plan.clone(),
                    form: cast.form,
                })),
                e.ty,
            )
        };
        let Ok(folded) = crate::simplify::simplify_node(ctx, cast_expr) else { return Ok(false) };
        if !matches!(folded.kind, ExprKind::Const(_)) {
            return Ok(false);
        }
        // Keep a separate synthetic PHV attnum for the coerced constant (PG `join:3768, 5752`:
        // `USING` casts an `int4` const to `'1'::bigint` / `'123'::bigint` while un-cast refs stay `int4`).
        let attnum = if let Some((a, _)) = cast_computed.iter().find(|(_, ex)| *ex == folded) {
            *a
        } else {
            let base = i16::try_from(outputs.len()).map_err(|_| PgError::internal("too many subquery output columns"))?;
            let max_used = cast_computed.iter().map(|(a, _)| *a).max().unwrap_or(base).max(base);
            let next = max_used.checked_add(1).ok_or_else(|| PgError::internal("too many subquery computed columns"))?;
            cast_computed.push((next, folded.clone()));
            next
        };
        *e = BoundExpr::column(depth, rt, attnum, folded.ty).collated(folded.collation);
        Ok(true)
    };
    let mut replace = |e: &mut BoundExpr, depth: u32, at: Seen| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        let attnum = c.attnum;
        let (mut output, stays) = match usize::try_from(attnum).ok().map(|n| n.checked_sub(1)) {
            // All columns: what an outer join adds is no row at all, not one of NULLs.
            Some(None) => {
                let row = RowExpr { args: outputs.clone(), names: names.clone(), explicit_cast: false, join_alias: None, version: None };
                (BoundExpr::new(ExprKind::Row(Box::new(row)), e.ty), at != Seen::Plain || by_name.always.contains(&true))
            }
            Some(Some(i)) => {
                let output = outputs.get(i).ok_or_else(|| PgError::internal("column of a sub-query out of range"))?.clone();
                let stays = match at {
                    Seen::Plain => false,
                    Seen::Nulled => by_name.nulled[i],
                };
                (output, stays || by_name.always[i])
            }
            None => return Err(PgError::internal("column of a sub-query out of range")),
        };
        if stays {
            if !computed.iter().any(|(a, _)| *a == attnum) {
                computed.push((attnum, output));
            }
            return Ok(true);
        }
        if depth > 0 {
            walk_expr(&mut output, 0, &mut |e, below| {
                match &mut e.kind {
                    ExprKind::Column(c) if c.levels_up >= below => {
                        c.levels_up += depth;
                    }
                    ExprKind::SqlValue(pgarbor_sql::ir::SqlValueOp::LostColumn { levels_up, .. }) if *levels_up >= below => {
                        *levels_up += depth;
                    }
                    _ => {}
                }
                Ok(false)
            })?;
        }
        *e = output;
        Ok(true)
    };
    References { rt, f: &mut replace, cast_f: Some(&mut cast_replace) }.select(sel)?;
    if !cast_computed.is_empty() {
        // Place coerced constant PHVs (e.g. `USING` casting `int4` const to `'1'::bigint` /
        // `'123'::bigint`) at the innermost enclosing join that preserves `rt`, matching PG
        // `join:3770, 5761`.
        let join_members = enclosing_preserved_join_members(&sel.from, rt).unwrap_or_else(|| vec![rt]);
        let fresh_rt = sel.range_table.len() as u32 + 1;
        sel.range_table.push(RangeEntry {
            alias: "*PHV*".into(),
            written_alias: false,
            visible: false,
            kind: RangeKind::Computed { exprs: cast_computed, members: join_members },
            columns: Vec::new(),
            lateral: false,
            access: pgarbor_sql::ir::AccessNeeded::default(),
        });
        let att_start = i16::try_from(outputs.len()).unwrap_or(i16::MAX);
        let mut rebind = |e: &mut BoundExpr, depth: u32| {
            if let ExprKind::Column(c) = &mut e.kind
                && c.levels_up == depth
                && c.rt_index == rt
                && c.attnum > att_start
            {
                c.rt_index = fresh_rt;
            }
            Ok(false)
        };
        for item in &mut sel.from {
            walk_from(item, 0, &mut rebind)?;
        }
        walk_range(&mut sel.range_table, 0, &mut rebind)?;
        walk_select(sel, 0, &mut rebind)?;
    }
    let mut conditions = sub.where_.map(split_conjuncts).unwrap_or_default();
    // A sub-query without FROM has one row, which stands by itself only where a join or a value needs it.
    let alone = matches!(sel.from.as_slice(), [FromItem::Range(_)]);
    let needed_by_phv = sel.range_table.iter().enumerate().any(|(i, e)| {
        i + 1 != rt as usize && matches!(&e.kind, RangeKind::Computed { members, .. } if members.contains(&rt))
    });
    if sub.from.is_empty() && !alone && (place.joined || !computed.is_empty() || keep_one_row || needed_by_phv) {
        members.push(one_row(sel));
        sub.from = members.iter().map(|r| FromItem::Range(*r)).collect();
    }
    let lateral_outer_qual = was_lateral
        && conditions.iter().any(|c| {
            let mut outside = false;
            let _ = walk_expr(&mut c.clone(), 0, &mut |e, depth| {
                outside |= matches!(&e.kind, ExprKind::Column(col) if col.levels_up == depth && !members.contains(&col.rt_index));
                Ok(false)
            });
            outside
        });
    let has_outer_join = {
        fn check(item: &FromItem) -> bool {
            match item {
                FromItem::Range(_) => false,
                FromItem::Join(j) => {
                    matches!(j.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full)
                        || check(&j.left)
                        || check(&j.right)
                }
            }
        }
        sel.from.iter().any(check)
    };
    if (place.full || ((place.joined || has_outer_join) && lateral_outer_qual)) && !conditions.is_empty() {
        // Keep conditions attached to the pulled-up subtree (PG `prepjointree.c:1634-1638`):
        // a full join takes no side conditions, and a lateral subquery's quals referencing
        // an outer relation must not migrate to outer WHERE and wrongly reduce an outer join
        // to an INNER JOIN (`join:5659`).
        let row = one_row(sel);
        let quals = conjunction(std::mem::take(&mut conditions));
        sub.from = sub.from.into_iter().reduce(|left, right| join(left, right, None)).map(|item| join(item, FromItem::Range(row), quals)).into_iter().collect();
    }
    for (i, entry) in sel.range_table.iter_mut().enumerate() {
        if i + 1 == rt as usize {
            entry.kind = RangeKind::Computed { exprs: computed.clone(), members: members.clone() };
        } else if let RangeKind::Computed { members: other, .. } = &mut entry.kind
            && let Some(pos) = other.iter().position(|&m| m == rt)
        {
            other.remove(pos);
            for &m in &members {
                if !other.contains(&m) {
                    other.push(m);
                }
            }
        }
    }

    let mut new = Some((sub.from, conditions));
    let mut quals: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
    let mut from = Vec::with_capacity(sel.from.len());
    for item in std::mem::take(&mut sel.from) {
        if let (FromItem::Range(r), Some((items, conditions))) = (&item, &mut new)
            && *r == rt
        {
            from.append(items);
            // Prepend pulled-up subquery quals to match PG `pull_up_simple_subquery` (`join:9226, 9240`).
            conditions.append(&mut quals);
            quals = std::mem::take(conditions);
            new = None;
            continue;
        }
        if let Some((items, _)) = &mut new
            && items.len() > 2
            && !matches!(item, FromItem::Range(r) if r == rt)
        {
            group_computed_lists(&sel.range_table, items);
        }
        from.extend(put(item, rt, &mut new, &mut quals));
    }
    sel.from = from;
    sel.where_ = conjunction(quals);
    Ok(())
}

/// Nest contiguous FROM items belonging to a pulled-up subquery's `RangeKind::Computed` member list
/// (inner lists first) before `put` folds a pulled-up subquery into a join tree, preserving
/// `from_collapse_limit` boundaries (`join:4642, 4651`).
fn group_computed_lists(entries: &[RangeEntry], items: &mut Vec<FromItem>) {
    let mut lists: Vec<&Vec<u32>> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            RangeKind::Computed { members, .. } if members.len() >= 2 => Some(members),
            _ => None,
        })
        .collect();
    lists.sort_by_key(|members| members.len());
    for members in lists {
        let inside = |item: &FromItem| {
            let mut rels = Vec::new();
            ranges_of(item, &mut rels);
            !rels.is_empty() && rels.iter().all(|r| members.contains(r))
        };
        let Some(start) = items.iter().position(inside) else { continue };
        let count = items.iter().skip(start).take_while(|item| inside(item)).count();
        if count < 2 || count == items.len() {
            continue;
        }
        let part: Vec<FromItem> = items.drain(start..start + count).collect();
        if let Some(nested) = part.into_iter().reduce(|left, right| join(left, right, None)) {
            items.insert(start, nested);
        }
    }
}

fn enclosing_preserved_join_members(from: &[FromItem], rt: u32) -> Option<Vec<u32>> {
    fn visit(item: &FromItem, rt: u32) -> Option<Vec<u32>> {
        let FromItem::Join(j) = item else { return None };
        if let Some(inner) = visit(&j.left, rt).or_else(|| visit(&j.right, rt)) {
            return Some(inner);
        }
        if crate::placeholder::nulled_within(item, rt) == Some(false) {
            let mut members = Vec::new();
            collect_range_ids(item, &mut members);
            return (members.len() > 1).then_some(members);
        }
        None
    }
    fn collect_range_ids(item: &FromItem, out: &mut Vec<u32>) {
        match item {
            FromItem::Range(r) => {
                if !out.contains(r) {
                    out.push(*r);
                }
            }
            FromItem::Join(j) => {
                collect_range_ids(&j.left, out);
                collect_range_ids(&j.right, out);
            }
        }
    }
    from.iter().find_map(|item| visit(item, rt))
}

fn join(left: FromItem, right: FromItem, quals: Option<BoundExpr>) -> FromItem {
    FromItem::Join(Box::new(JoinItem { kind: JoinKind::Inner, left, right, quals, using: Vec::new(), using_alias: None, alias: None }))
}

/// A new range entry of `sel` for the row of a sub-query without `FROM`.
fn one_row(sel: &mut BoundSelect) -> u32 {
    sel.range_table.push(crate::one_row::entry());
    sel.range_table.len() as u32
}

/// Replace `null_unless_join_row` whole-row wrappers (`CASE WHEN (r1.* IS NULL AND r2.* IS NULL ...) THEN NULL::record ELSE ROW(...) END`)
/// with a `PlaceHolderVar` (`RangeKind::Computed`) evaluated at the join's member rels (`join:3660, 3709, 3804, 3836, 3877`).
/// Matching PG 18.7, this avoids emitting `CASE WHEN ... IS NOT DISTINCT FROM NULL` wrappers and keeps
/// join-whole-row evaluation at the join node itself rather than pulling `tableoid` or child rows upward.
fn lift_join_whole_rows(sel: &mut BoundSelect) -> Result<bool> {
    let orig_len = sel.range_table.len();
    let mut added: Vec<RangeEntry> = Vec::new();
    let mut changed = false;
    let from_snapshot = sel.from.clone();
    let mut visit = |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        let Some((mut present, mut row_expr, alias)) = match_null_unless_join_row(e, depth, orig_len) else {
            return Ok(false);
        };
        if let Some(join_members) = find_join_alias_members(&from_snapshot, &alias, &present) {
            for m in join_members {
                if !present.contains(&m) {
                    present.push(m);
                }
            }
        }
        if depth > 0 {
            let mut has_local = false;
            let _ = walk_expr(&mut row_expr, 0, &mut |x, d| {
                if let ExprKind::Column(c) = &x.kind {
                    if c.levels_up >= d && c.levels_up < d + depth {
                        has_local = true;
                    }
                }
                Ok(false)
            });
            if has_local {
                return Ok(false);
            }
            walk_expr(&mut row_expr, 0, &mut |x, d| {
                if let ExprKind::Column(c) = &mut x.kind && c.levels_up >= d + depth {
                    c.levels_up -= depth;
                }
                Ok(false)
            })?;
        }
        let ph_rt = (orig_len + added.len() + 1) as u32;
        let row_ty = e.ty;
        added.push(RangeEntry {
            kind: RangeKind::Computed { exprs: vec![(1, row_expr)], members: present },
            alias: String::new(),
            written_alias: false,
            columns: vec![pgarbor_sql::ir::RangeColumn {
                name: String::new(),
                ty: row_ty,
                dropped: false,
                mark: Default::default(),
            }],
            lateral: false,
            visible: false,
            access: Default::default(),
        });
        *e = BoundExpr::column(depth, ph_rt, 1, row_ty);
        changed = true;
        Ok(true)
    };
    let mut from = std::mem::take(&mut sel.from);
    for item in &mut from {
        walk_from(item, 0, &mut visit)?;
    }
    let mut range_table = std::mem::take(&mut sel.range_table);
    walk_range(&mut range_table, 0, &mut visit)?;
    walk_select(sel, 0, &mut visit)?;
    sel.from = from;
    sel.range_table = range_table;
    sel.range_table.extend(added);
    Ok(changed)
}

fn find_join_alias_members(from: &[FromItem], alias: &str, present: &[u32]) -> Option<Vec<u32>> {
    for item in from {
        let FromItem::Join(j) = item else { continue };
        if j.alias.as_ref().is_some_and(|a| a.name == alias) {
            let mut members = Vec::new();
            ranges_of(item, &mut members);
            if present.iter().all(|p| members.contains(p)) {
                return Some(members);
            }
        }
        if let Some(found) = find_join_alias_members(std::slice::from_ref(&j.left), alias, present)
            .or_else(|| find_join_alias_members(std::slice::from_ref(&j.right), alias, present))
        {
            return Some(found);
        }
    }
    None
}

fn match_null_unless_join_row(e: &BoundExpr, depth: u32, rt_len: usize) -> Option<(Vec<u32>, BoundExpr, String)> {
    let ExprKind::Case(case) = &e.kind else { return None };
    if case.arg.is_some() || case.arms.len() != 1 {
        return None;
    }
    let arm = &case.arms[0];
    if !matches!(&arm.result.kind, ExprKind::Const(pgarbor_types::Datum::Null)) || arm.result.ty != e.ty {
        return None;
    }
    let default = case.default.as_deref()?;
    let ExprKind::Row(row) = &default.kind else { return None };
    let alias = row.join_alias.clone()?;
    if default.ty != e.ty {
        return None;
    }
    let mut present = Vec::new();
    fn collect_whole_row_nulls(expr: &BoundExpr, depth: u32, rt_len: usize, out: &mut Vec<u32>) -> bool {
        match &expr.kind {
            ExprKind::Bool(b) if b.op == pgarbor_sql::ir::BoolOp::And => {
                b.args.iter().all(|a| collect_whole_row_nulls(a, depth, rt_len, out))
            }
            ExprKind::NullTest(nt) if nt.is_null && !nt.row_semantics => {
                let ExprKind::Column(c) = &nt.arg.kind else { return false };
                if c.levels_up != depth || c.attnum != 0 || c.rt_index == 0 || c.rt_index as usize > rt_len {
                    return false;
                }
                if !out.contains(&c.rt_index) {
                    out.push(c.rt_index);
                }
                true
            }
            _ => false,
        }
    }
    if !collect_whole_row_nulls(&arm.cond, depth, rt_len, &mut present) || present.is_empty() {
        return None;
    }
    // Include any same-level range entries referenced by the row's columns so the synthetic PHV
    // covers every member of the join (e.g. `v CROSS JOIN i8` where `null_unless_join_row` only
    // tested `v.*`).
    let mut row_clone = default.clone();
    let _ = walk_expr(&mut row_clone, 0, &mut |x, d| {
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == d + depth
            && c.rt_index > 0
            && (c.rt_index as usize) <= rt_len
            && !present.contains(&c.rt_index)
        {
            present.push(c.rt_index);
        }
        Ok(false)
    });
    Some((present, default.clone(), alias))
}

/// Whether a condition of an outer join, or of a join below one, names a relation of a query above (PG
/// `jointree_contains_lateral_outer_refs`). Merged into that query it would leave the join it belongs to and filter the
/// rows the join has to keep.
fn outer_join_reads_outside(item: &FromItem, restricted: bool) -> Result<bool> {
    pgarbor_common::stack::check()?;
    let FromItem::Join(j) = item else { return Ok(false) };
    let restricted = restricted || j.kind != JoinKind::Inner;
    let mut outside = false;
    if let Some(quals) = j.quals.as_ref().filter(|_| restricted) {
        walk_expr(&mut quals.clone(), 0, &mut |e, depth| {
            outside |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth);
            Ok(false)
        })?;
    }
    Ok(outside || outer_join_reads_outside(&j.left, restricted)? || outer_join_reads_outside(&j.right, restricted)?)
}

fn reads_outside(entry: &RangeEntry) -> Result<bool> {
    let mut outside = false;
    walk_range(std::slice::from_mut(&mut entry.clone()), 0, &mut |e, depth| {
        outside |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth);
        Ok(false)
    })?;
    Ok(outside)
}

/// `item` with the new items in the place of entry `rt`, `None` if nothing is left of it. Their conditions go to the
/// closest join that may test them, or to `above`.
pub(crate) fn put(item: FromItem, rt: u32, new: &mut Option<(Vec<FromItem>, Vec<BoundExpr>)>, above: &mut Vec<BoundExpr>) -> Option<FromItem> {
    match item {
        FromItem::Range(r) if r == rt => {
            let (items, mut conditions) = new.take()?;
            if items.len() > 1 && conditions.iter().any(BoundExpr::is_false_const) {
                let (falses, rest): (Vec<_>, Vec<_>) = conditions.into_iter().partition(BoundExpr::is_false_const);
                conditions = rest;
                let quals = conjunction(falses);
                let mut iter = items.into_iter();
                let first = iter.next()?;
                let last = iter.next()?;
                let mut joined = join(first, last, quals);
                for next in iter {
                    joined = join(joined, next, None);
                }
                conditions.append(above);
                *above = conditions;
                return Some(joined);
            }
            conditions.append(above);
            *above = conditions;
            items.into_iter().reduce(|left, right| join(left, right, None))
        }
        FromItem::Range(_) => Some(item),
        FromItem::Join(j) => {
            let JoinItem { kind, left, right, quals, using, using_alias, alias } = *j;
            let (mut of_left, mut of_right) = (Vec::new(), Vec::new());
            let left = put(left, rt, new, &mut of_left);
            let right = put(right, rt, new, &mut of_right);
            let mut own: Vec<BoundExpr> = quals.map(split_conjuncts).unwrap_or_default();
            // An outer or anti join keeps the rows of one side that match nothing, so that side is tested above it.
            // Prepend pulled-up child quals before own/above quals to match PG (`join:9226, 9240`).
            if matches!(kind, JoinKind::Left | JoinKind::Anti) {
                of_left.append(above);
                *above = of_left;
            } else {
                of_left.append(&mut own);
                own = of_left;
            }
            if kind == JoinKind::Right {
                of_right.append(above);
                *above = of_right;
            } else {
                of_right.append(&mut own);
                own = of_right;
            }
            match (left, right) {
                (Some(left), Some(right)) => {
                    Some(FromItem::Join(Box::new(JoinItem { kind, left, right, quals: conjunction(own), using, using_alias, alias })))
                }
                (left, right) => {
                    own.append(above);
                    *above = own;
                    left.or(right)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::model::RelKind;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{
        AccessNeeded, AssignTarget, Assignment, BoundMergeWhen, BoundValues, ColumnMark, RangeColumn, TargetTable,
    };
    use pgarbor_types::{Datum, TypeId};

    fn with_state<T>(f: impl FnOnce(&mut PlannerState<'_>) -> Result<T>) -> Result<T> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        f(&mut st)
    }

    fn dummy_table() -> TargetTable {
        TargetTable {
            oid: 16384,
            namespace: 2200,
            schema: "public".into(),
            name: "t".into(),
            kind: RelKind::Table,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        }
    }

    fn col_meta(name: &str, ty: TypeId) -> RangeColumn {
        RangeColumn { name: name.into(), ty, dropped: false, mark: ColumnMark::Plain }
    }

    fn merge_with_values(match_kind: MergeMatchKind, action: MergeActionKind) -> BoundMerge {
        BoundMerge {
            target: dummy_table(),
            target_rt: 1,
            range_table: vec![
                RangeEntry {
                    alias: "t".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Relation {
                        oid: 16384,
                        schema: "public".into(),
                        name: "t".into(),
                        rel_kind: RelKind::Table,
                        only: false,
                        pseudo: None,
                        sample: None,
                    },
                    columns: vec![col_meta("id", TypeId::INT4), col_meta("v", TypeId::INT4)],
                    lateral: false,
                    access: AccessNeeded::default(),
                },
                RangeEntry {
                    alias: "s".into(),
                    written_alias: false,
                    visible: true,
                    kind: RangeKind::Values {
                        values: BoundValues {
                            rows: vec![vec![
                                BoundExpr::constant(Datum::Int4(10), TypeId::INT4),
                                BoundExpr::constant(Datum::Int4(99), TypeId::INT4),
                            ]],
                            types: vec![TypeId::INT4, TypeId::INT4],
                        },
                    },
                    columns: vec![col_meta("id", TypeId::INT4), col_meta("v", TypeId::INT4)],
                    lateral: false,
                    access: AccessNeeded::default(),
                },
            ],
            ctes: Vec::new(),
            source: FromItem::Range(2),
            join_condition: BoundExpr::column(0, 2, 1, TypeId::INT4),
            target_quals: Vec::new(),
            whens: vec![BoundMergeWhen { match_kind, condition: None, action }],
            returning: vec![TargetEntry {
                expr: BoundExpr::column(0, 2, 2, TypeId::INT4),
                name: "v".into(),
                junk: false,
                origin: None,
            }],
            action_rt: 3,
            old_rt: 4,
            new_rt: 5,
        }
    }

    #[test]
    fn pull_up_merge_inlines_single_row_values_on_inner_join() -> Result<()> {
        with_state(|st| {
            let assign = Assignment {
                targets: vec![AssignTarget { attnum: 2, name: "v".into(), ty: TypeId::INT4 }],
                value: BoundExpr::column(0, 2, 2, TypeId::INT4),
            };
            let m = merge_with_values(MergeMatchKind::Matched, MergeActionKind::Update { assignments: vec![assign] });
            let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
            assert!(matches!(out.join_condition.kind, ExprKind::Const(Datum::Int4(10))));
            assert!(matches!(out.returning[0].expr.kind, ExprKind::Const(Datum::Int4(99))));
            let MergeActionKind::Update { assignments } = &out.whens[0].action else {
                return Err(PgError::internal("expected update"));
            };
            assert!(matches!(assignments[0].value.kind, ExprKind::Const(Datum::Int4(99))));
            Ok(())
        })
    }

    #[test]
    fn pull_up_merge_wraps_nullable_source_values_in_computed_phv() -> Result<()> {
        with_state(|st| {
            let m = merge_with_values(MergeMatchKind::NotMatchedBySource, MergeActionKind::Delete);
            let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
            // Source is on the nullable side of LEFT JOIN: constant expressions must stay wrapped in Computed (PHV).
            assert!(matches!(&out.range_table[1].kind, RangeKind::Computed { exprs, members } if !exprs.is_empty() && !members.is_empty()));
            assert!(matches!(out.returning[0].expr.kind, ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 2));
            Ok(())
        })
    }

    #[test]
    fn pull_up_merge_skips_target_subquery_and_bails_when_where_escapes() -> Result<()> {
        with_state(|st| {
            let mut m = merge_with_values(MergeMatchKind::NotMatchedByTarget, MergeActionKind::DoNothing);
            let mut sub = BoundSelect::empty();
            sub.where_ = Some(BoundExpr::bool_const(false));
            sub.target_list = vec![
                TargetEntry { expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4), name: "id".into(), junk: false, origin: None },
                TargetEntry { expr: BoundExpr::constant(Datum::Int4(2), TypeId::INT4), name: "v".into(), junk: false, origin: None },
            ];
            m.range_table[1].kind = RangeKind::Subquery {
                query: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(sub)),
                    output: Vec::new(),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
            };
            // On source LEFT JOIN target, a WHERE on source cannot be pushed into ON, so pull_up_merge bails out.
            assert!(pull_up_merge(st, &m)?.is_none());
            Ok(())
        })
    }

    #[test]
    fn pull_up_allows_sublink_outputs_with_outer_grouping_and_plain_group_by() -> Result<()> {
        with_state(|st| {
            let sublink_query = BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(BoundSelect {
                    target_list: vec![TargetEntry {
                        expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                        name: "?column?".into(),
                        junk: false,
                        origin: None,
                    }],
                    ..BoundSelect::empty()
                })),
                output: vec![pgarbor_sql::ir::OutputColumn {
                    name: "?column?".into(),
                    ty: TypeId::INT4,
                    origin: None,
                }],
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            };
            let sublink_expr = BoundExpr::new(
                ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
                    kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    subquery: std::sync::Arc::new(sublink_query),
                })),
                TypeId::INT4,
            );
            let grouping_sub = BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(BoundSelect {
                    target_list: vec![TargetEntry {
                        expr: BoundExpr::new(
                            ExprKind::Grouping(Box::new(pgarbor_sql::ir::GroupingExpr {
                                args: vec![0],
                                exprs: Vec::new(),
                                mask_slot: None,
                                levels_up: 1,
                            })),
                            TypeId::INT4,
                        ),
                        name: "grouping".into(),
                        junk: false,
                        origin: None,
                    }],
                    ..BoundSelect::empty()
                })),
                output: vec![pgarbor_sql::ir::OutputColumn {
                    name: "grouping".into(),
                    ty: TypeId::INT4,
                    origin: None,
                }],
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            };
            let grouping_expr = BoundExpr::new(
                ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
                    kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    subquery: std::sync::Arc::new(grouping_sub),
                })),
                TypeId::INT4,
            );
            let mut sel = BoundSelect::empty();
            sel.range_table = vec![RangeEntry {
                alias: "v".into(),
                written_alias: false,
                visible: true,
                kind: RangeKind::Values {
                    values: BoundValues { rows: vec![vec![sublink_expr.clone()]], types: vec![TypeId::INT4] },
                },
                columns: vec![col_meta("v1", TypeId::INT4)],
                lateral: false,
                access: AccessNeeded::default(),
            }];
            sel.from = vec![FromItem::Range(1)];
            sel.target_list = vec![
                TargetEntry { expr: grouping_expr, name: "grouping".into(), junk: false, origin: None },
                TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "v1".into(), junk: true, origin: None },
            ];
            sel.group_by.exprs = vec![1];
            let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected VALUES sublink pull-up"))?;
            assert!(pulled.from.is_empty());
            assert_eq!(pulled.target_list[1].expr, sublink_expr);
            Ok(())
        })
    }

    #[test]
    fn pull_up_merge_drops_inner_joined_fromless_subquery_without_one_row() -> Result<()> {
        with_state(|st| {
            let mut m = merge_with_values(MergeMatchKind::Matched, MergeActionKind::Delete);
            m.range_table.push(RangeEntry {
                alias: "pt1".into(),
                written_alias: false,
                visible: true,
                kind: RangeKind::Relation {
                    oid: 16385,
                    schema: "public".into(),
                    name: "pt1".into(),
                    rel_kind: RelKind::Table,
                    only: false,
                    pseudo: None,
                    sample: None,
                },
                columns: vec![col_meta("a", TypeId::INT4)],
                lateral: false,
                access: AccessNeeded::default(),
            });
            m.range_table[1].kind = RangeKind::Subquery {
                query: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(BoundSelect {
                        target_list: vec![TargetEntry {
                            expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                            name: "pid".into(),
                            junk: false,
                            origin: None,
                        }],
                        ..BoundSelect::empty()
                    })),
                    output: Vec::new(),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
            };
            m.range_table[1].columns = vec![col_meta("pid", TypeId::INT4)];
            m.source = FromItem::Join(Box::new(JoinItem {
                kind: JoinKind::Inner,
                left: FromItem::Range(2),
                right: FromItem::Range(3),
                quals: Some(BoundExpr::column(0, 2, 1, TypeId::INT4)),
                using: Vec::new(),
                using_alias: None,
                alias: None,
            }));
            m.returning.clear();
            let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
            assert_eq!(out.source, FromItem::Range(3));
            assert!(out.range_table.iter().all(|r| r.alias != "*RESULT*"));
            Ok(())
        })
    }

    #[test]
    fn references_visit_descends_into_grouping_exprs() -> Result<()> {
        let mut grp = BoundExpr::new(
            ExprKind::Grouping(Box::new(pgarbor_sql::ir::GroupingExpr {
                args: vec![0],
                exprs: vec![BoundExpr::column(0, 2, 1, TypeId::INT4)],
                mask_slot: None,
                levels_up: 0,
            })),
            TypeId::INT4,
        );
        let mut hits = 0usize;
        let mut refs = References {
            rt: 2,
            f: &mut |e, depth, _| {
                assert_eq!(depth, 0);
                assert!(matches!(&e.kind, ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 1));
                hits += 1;
                Ok(false)
            },
            cast_f: None,
        };
        refs.visit(&mut grp, 0, Seen::Plain)?;
        assert_eq!(hits, 1);

        let mut other = References {
            rt: 9,
            f: &mut |_, _, _| {
                hits += 1;
                Ok(false)
            },
            cast_f: None,
        };
        other.visit(&mut grp, 0, Seen::Plain)?;
        assert_eq!(hits, 1);
        Ok(())
    }

    #[test]
    fn named_follows_computed_phv_members_for_lateral_same_oj() {
        // t1 LEFT JOIN ((t2 LEFT JOIN t3) INNER JOIN ss2) where ss1 (Computed over t3) is referenced
        // by ss2 (subselect:2601): t3 is nulled by both t1 LJ and t2 LJ, so ss1.x follows ss2.
        let mut sel = BoundSelect::empty();
        let entry = |alias: &str, kind: RangeKind| RangeEntry {
            alias: alias.into(),
            written_alias: false,
            visible: true,
            kind,
            columns: vec![col_meta("q1", TypeId::INT8)],
            lateral: false,
            access: AccessNeeded::default(),
        };
        let rel = RangeKind::Relation {
            oid: 16384,
            schema: "public".into(),
            name: "int8_tbl".into(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        };
        sel.range_table = vec![
            entry("t1", rel.clone()),
            entry("t2", rel.clone()),
            entry("t3", rel.clone()),
            entry("ss1", RangeKind::Computed { exprs: vec![(1, BoundExpr::column(0, 3, 1, TypeId::INT8))], members: vec![3] }),
            entry("ss2", rel),
        ];
        sel.from = vec![FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Left,
            left: FromItem::Range(1),
            right: FromItem::Join(Box::new(JoinItem {
                kind: JoinKind::Inner,
                left: FromItem::Join(Box::new(JoinItem {
                    kind: JoinKind::Left,
                    left: FromItem::Range(2),
                    right: FromItem::Range(3),
                    quals: None,
                    using: Vec::new(),
                    using_alias: None,
                    alias: None,
                })),
                right: FromItem::Range(5),
                quals: None,
                using: Vec::new(),
                using_alias: None,
                alias: None,
            })),
            quals: None,
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }))];
        let phv_col = BoundExpr::column(0, 4, 1, TypeId::INT8);
        let res = named(&sel, 5, &[phv_col.clone()], &[5]);
        assert!(!res.nulled[0], "ss1 (over t3) is under the same outer join as ss2 and must not re-wrap");

        // When ss2 is instead on the nullable side of t2 LJ (t1 LJ ((t2 LJ t3) LEFT JOIN ss2)),
        // t2 LJ_outer nulls ss2 without nulling t3, so ss1.x MUST be wrapped (subselect:2680).
        let mut sel_left = sel;
        if let FromItem::Join(j1) = &mut sel_left.from[0]
            && let FromItem::Join(j2) = &mut j1.right
        {
            j2.kind = JoinKind::Left;
        }
        let res_left = named(&sel_left, 5, &[phv_col], &[5]);
        assert!(res_left.nulled[0], "ss2 nulled by an outer join not nulling t3 must re-wrap ss1");
    }

    #[test]
    fn merge_and_put_prepend_pulled_up_subquery_quals() -> Result<()> {
        let rel = RangeKind::Relation {
            oid: 16384,
            schema: "public".into(),
            name: "sl".into(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        };
        let entry = |alias: &str, kind: RangeKind| RangeEntry {
            alias: alias.into(),
            written_alias: false,
            visible: true,
            kind,
            columns: vec![col_meta("a", TypeId::INT4), col_meta("c", TypeId::INT4)],
            lateral: false,
            access: AccessNeeded::default(),
        };
        let not_null = |rt: u32, attnum: i16| {
            BoundExpr::new(
                ExprKind::NullTest(Box::new(pgarbor_sql::ir::NullTest {
                    arg: BoundExpr::column(0, rt, attnum, TypeId::INT4),
                    is_null: false,
                    row_semantics: false,
                })),
                TypeId::BOOL,
            )
        };
        let mut above = vec![not_null(2, 1)];
        let mut new = Some((vec![FromItem::Range(3)], vec![not_null(3, 2)]));
        let out = put(FromItem::Range(1), 1, &mut new, &mut above);
        assert_eq!(out, Some(FromItem::Range(3)));
        assert_eq!(above, vec![not_null(3, 2), not_null(2, 1)], "put() must prepend child quals");

        let mut sub = BoundSelect::empty();
        sub.range_table = vec![entry("sl", rel.clone())];
        sub.from = vec![FromItem::Range(1)];
        sub.where_ = Some(not_null(1, 2));
        sub.target_list = vec![
            TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None },
            TargetEntry { expr: BoundExpr::column(0, 1, 2, TypeId::INT4), name: "c".into(), junk: false, origin: None },
        ];
        let mut sel = BoundSelect::empty();
        sel.range_table = vec![
            entry(
                "s",
                RangeKind::Subquery {
                    query: Box::new(BoundQuery {
                        ctes: Vec::new(),
                        body: QueryBody::Select(Box::new(sub)),
                        output: Vec::new(),
                        order_by: Vec::new(),
                        limit: None,
                        offset: None,
                        limit_with_ties: false,
                        limit_all: false,
                        locking: Vec::new(),
                    }),
                },
            ),
            entry("t", rel),
        ];
        sel.from = vec![FromItem::Range(1), FromItem::Range(2)];
        sel.where_ = Some(not_null(2, 1));
        sel.target_list = vec![TargetEntry {
            expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
            name: "a".into(),
            junk: false,
            origin: None,
        }];
        with_state(|st| {
            let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected pull-up"))?;
            let conj = split_conjuncts(pulled.where_.ok_or_else(|| PgError::internal("missing WHERE"))?);
            assert_eq!(conj, vec![not_null(3, 2), not_null(2, 1)], "merge() must prepend subquery quals");
            Ok(())
        })
    }

    #[test]
    fn merge_keeps_lateral_outer_qual_inside_pulled_up_subtree() -> Result<()> {
        let rel = RangeKind::Relation {
            oid: 16384,
            schema: "public".into(),
            name: "int8_tbl".into(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        };
        let entry = |alias: &str, kind: RangeKind, lateral: bool| RangeEntry {
            alias: alias.into(),
            written_alias: false,
            visible: true,
            kind,
            columns: vec![col_meta("q1", TypeId::INT8), col_meta("q2", TypeId::INT8)],
            lateral,
            access: AccessNeeded::default(),
        };
        let eq_op = pgarbor_sql::ir::OpRef {
            op: 410,
            proc: 467,
            name: "=".into(),
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let mut sub = BoundSelect::empty();
        sub.range_table = vec![entry("t3", rel.clone(), false)];
        sub.from = vec![FromItem::Range(1)];
        sub.where_ = Some(BoundExpr::new(
            ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr {
                op: eq_op,
                args: vec![BoundExpr::column(1, 2, 1, TypeId::INT8), BoundExpr::column(1, 2, 2, TypeId::INT8)],
            })),
            TypeId::BOOL,
        ));
        sub.target_list = vec![
            TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT8), name: "q1".into(), junk: false, origin: None },
            TargetEntry { expr: BoundExpr::column(0, 1, 2, TypeId::INT8), name: "q2".into(), junk: false, origin: None },
        ];
        let mut sel = BoundSelect::empty();
        sel.range_table = vec![
            entry("t1", rel.clone(), false),
            entry("t2", rel, false),
            entry(
                "ss",
                RangeKind::Subquery {
                    query: Box::new(BoundQuery {
                        ctes: Vec::new(),
                        body: QueryBody::Select(Box::new(sub)),
                        output: Vec::new(),
                        order_by: Vec::new(),
                        limit: None,
                        offset: None,
                        limit_with_ties: false,
                        limit_all: false,
                        locking: Vec::new(),
                    }),
                },
                true,
            ),
        ];
        sel.from = vec![
            FromItem::Join(Box::new(JoinItem {
                kind: JoinKind::Left,
                left: FromItem::Range(1),
                right: FromItem::Range(2),
                quals: None,
                using: Vec::new(),
                using_alias: None,
                alias: None,
            })),
            FromItem::Range(3),
        ];
        sel.target_list = vec![TargetEntry {
            expr: BoundExpr::column(0, 1, 1, TypeId::INT8),
            name: "q1".into(),
            junk: false,
            origin: None,
        }];
        with_state(|st| {
            let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected lateral pull-up"))?;
            assert!(pulled.where_.is_none(), "lateral qual must stay in pulled-up subtree, not outer WHERE");
            assert!(matches!(&pulled.from[1], FromItem::Join(j) if j.kind == JoinKind::Inner && j.quals.is_some()));
            Ok(())
        })
    }
}
