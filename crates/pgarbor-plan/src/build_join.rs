//! FROM/JOIN construction, semijoin attachment, column usage tracking, and range-function
//! inlining for [`super`].
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_select};
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, ExprKind, FromItem, JoinKind, RangeEntry, RangeKind,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

use super::build_scan::collapse_whole_row_field;
use super::{
    add_table_identity, build_range_scan, entry_at, scan_to_plan, ScanExtras,
};
use crate::context::PlannerState;
use crate::join;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::JoinType;
use crate::planner::{
    system_column, PG_COLUMN_COMPRESSION, PG_COLUMN_SIZE, PG_COLUMN_TOAST_CHUNK_ID, STORED_FORMS_ATTNUM,
};
use crate::pushdown;
use crate::semijoin;
use crate::simplify;

/// `plan` joined with what became of `EXISTS` and `IN` conditions on its rows.
pub(crate) fn join_pulled(
    st: &mut PlannerState,
    mut plan: LogicalPlan,
    sel: &BoundSelect,
    pulled: &[semijoin::PulledUp],
    extras: &ScanExtras,
) -> Result<LogicalPlan> {
    for p in pulled {
        pgarbor_common::stack::check()?;
        let mut right = build_from_clause(st, &BoundSelect { from: p.from.clone(), ..sel.clone() }, extras)?;
        add_table_identity(&mut right, &extras.identity, false);
        let quals = simplify::simplify_quals(st, p.quals.clone())?;
        let joining;
        (right, joining) = with_own_quals(st, right, quals)?;
        right = join_pulled(st, right, sel, &p.below, extras)?;
        let join_type = if p.anti { JoinType::Anti } else { JoinType::Semi };
        let lateral = p.from.iter().any(|item| item_is_lateral(&sel.range_table, item));
        plan = make_join(st, plan, right, join_type, joining, lateral);
    }
    Ok(plan)
}

/// `right`, the input of a semijoin with the conditions `quals`, with those that are about its rows alone, and the others.
fn with_own_quals(st: &mut PlannerState, right: LogicalPlan, quals: Vec<BoundExpr>) -> Result<(LogicalPlan, Vec<BoundExpr>)> {
    let (own, joining): (Vec<BoundExpr>, Vec<BoundExpr>) = quals.into_iter().partition(|q| {
        let rels = pushdown::expr_relids(q);
        !rels.is_empty() && rels.iter().all(|r| right.rels.contains(r))
    });
    let right = if own.is_empty() { right } else { pushdown::push_down_quals(st, right, own)? };
    Ok((right, joining))
}

/// What `sel` reads of its range entries. Sublinks and LATERAL items see the same rows as the level itself, so their
/// outer references count too.
pub(super) fn select_extras(sel: &BoundSelect) -> Result<ScanExtras> {
    let mut extras = ScanExtras::default();
    if sel.from.is_empty() {
        return Ok(extras);
    }
    let mut sel = sel.clone();
    let mut conditions: Vec<BoundExpr> = sel.where_.take().into_iter().collect();
    // What the columns of merged sub-queries stand for is read where these are computed.
    for entry in &mut sel.range_table {
        if let RangeKind::Computed { exprs, .. } = &mut entry.kind {
            conditions.extend(std::mem::take(exprs).into_iter().map(|(_, e)| e));
        }
    }
    for item in &mut sel.from {
        take_join_conditions(item, &mut conditions);
    }
    walk_select(&mut sel, 0, &mut |e, depth| {
        extras.note(e, depth);
        Ok(false)
    })?;
    extras.outside_conditions = extras.columns.len();
    for e in &mut conditions {
        walk_expr(e, 0, &mut |e, depth| {
            extras.note(e, depth);
            Ok(false)
        })?;
    }
    Ok(extras)
}

/// Move the `ON` conditions below `item` to `out`.
fn take_join_conditions(item: &mut FromItem, out: &mut Vec<BoundExpr>) {
    if let FromItem::Join(j) = item {
        take_join_conditions(&mut j.left, out);
        take_join_conditions(&mut j.right, out);
        out.extend(j.quals.take());
    }
}

/// For a query of one table, all of whose conditions its scan `plan` tests: note which columns nothing
/// else in `sel` reads ([`ScanReads::only_tested`]). Only a partial index can make use of that.
pub(super) fn note_columns_only_tested(st: &PlannerState, plan: &mut LogicalPlan, sel: &BoundSelect) -> Result<()> {
    let LogicalNode::Scan(scan) = &mut plan.node else { return Ok(()) };
    let ScanSource::Table { table, is_virtual: false } = &scan.source else { return Ok(()) };
    let Some(reads) = &mut scan.reads else { return Ok(()) };
    if !st.ctx.env.snapshot().indexes_of(table.oid).iter().any(|i| i.predicate.is_some()) {
        return Ok(());
    }
    let elsewhere = select_extras(&BoundSelect { where_: None, ..sel.clone() })?;
    let elsewhere = elsewhere.columns_of(scan.rt_index);
    reads.only_tested = reads.columns.iter().copied().filter(|c| !elsewhere.contains(c)).collect();
    reads.tested_by = scan.quals.clone();
    Ok(())
}

/// Whether `func` tells how a column is stored (`FuncCallExpr::packed_arg`).
fn is_storage_function(func: pgarbor_common::Oid) -> bool {
    matches!(func, PG_COLUMN_SIZE | PG_COLUMN_COMPRESSION | PG_COLUMN_TOAST_CHUNK_ID)
}

/// Give the functions that tell how a column is stored two more arguments: how its row keeps the values,
/// from the scan of the table, and the number of the column. Only for a column of a table in FROM, and
/// not for one that GROUP BY reduces to a single value. `None` if `sel` has no such call.
pub(super) fn bind_stored_forms(st: &PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    let mut changed = false;
    let mut out = sel.clone();
    let groups = sel.has_aggs || !sel.group_by.exprs.is_empty() || sel.group_by.sets.is_some();
    walk_select(&mut out, 0, &mut |e, depth| {
        let ExprKind::FuncCall(call) = &mut e.kind else { return Ok(false) };
        if !(call.packed_arg && is_storage_function(call.func)) {
            return Ok(false);
        }
        let [BoundExpr { kind: ExprKind::Column(c), .. }] = call.args.as_slice() else {
            // A flattened view or sub-query computes the value: nothing stores it.
            call.packed_arg = call.args.len() != 1;
            changed |= !call.packed_arg;
            return Ok(false);
        };
        let is_column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(k) if (k.levels_up, k.rt_index, k.attnum) == (0, c.rt_index, c.attnum));
        let grouped = sel.group_by.exprs.iter().filter_map(|i| sel.target_list.get(*i)).any(|t| is_column(&t.expr));
        if c.levels_up != depth || c.attnum <= 0 || grouped {
            return Ok(false);
        }
        let entry = entry_at(&sel.range_table, c.rt_index)?;
        let RangeKind::Relation { oid, .. } = &entry.kind else { return Ok(false) };
        if !same_column_everywhere(st, *oid, c.attnum) || depth > 0 && groups {
            return Ok(false);
        }
        let (rt_index, attnum) = (c.rt_index, c.attnum);
        call.args.push(BoundExpr::column(depth, rt_index, STORED_FORMS_ATTNUM, system_column(STORED_FORMS_ATTNUM).1));
        call.args.push(BoundExpr::constant(pgarbor_types::Datum::Int2(attnum), TypeId::of(pgarbor_types::oids::INT2)));
        changed = true;
        Ok(false)
    })?;
    Ok(changed.then_some(out))
}

/// Whether column `attnum` has that number in every table a scan of `oid` reads: the slot has the values
/// in the order of the table the row is in.
fn same_column_everywhere(st: &PlannerState, oid: Oid, attnum: i16) -> bool {
    let snap = st.ctx.env.snapshot();
    let Some(name) = snap.relation(oid).and_then(|r| r.column(attnum)).map(|c| &c.name) else { return false };
    snap.inheritance_tree(oid).into_iter().all(|member| {
        snap.relation(member).is_some_and(|r| {
            matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable)
                && r.column(attnum).is_some_and(|c| c.name == *name && !c.dropped)
        })
    })
}

/// Whether an expression of `sel` calls one of these functions.
pub(super) fn reads_stored_forms(sel: &BoundSelect) -> Result<bool> {
    let mut found = false;
    walk_select(&mut sel.clone(), 0, &mut |e, _| {
        found |= matches!(&e.kind, ExprKind::FuncCall(call) if call.packed_arg && call.args.len() == 1);
        Ok(found)
    })?;
    Ok(found)
}

/// Pull up comma-joined SQL SRFs in FROM whose inlined body is a plain FROM-less single-row SELECT
/// without OFFSET/LIMIT/WHERE/SRFs/sublinks/volatile calls (e.g. `extractq2_2_opt(int8_tbl)` ->
/// `int8_tbl.q2` directly on `Seq Scan on public.int8_tbl`).
pub(super) fn inline_simple_range_funcs(st: &mut PlannerState, sel: &BoundSelect, q: &BoundQuery) -> Result<Option<BoundSelect>> {
    if sel.from.len() < 2 || !q.locking.is_empty() || sel.group_by.sets.is_some() {
        return Ok(None);
    }
    let mut out: Option<BoundSelect> = None;
    let mut idx = 0usize;
    while idx < out.as_ref().unwrap_or(sel).from.len() {
        let cur = out.as_ref().unwrap_or(sel);
        if cur.from.len() < 2 {
            break;
        }
        let cur_idx = idx;
        let FromItem::Range(rt) = cur.from[cur_idx] else {
            idx += 1;
            continue;
        };
        let Some(entry) = (rt as usize).checked_sub(1).and_then(|i| cur.range_table.get(i)) else {
            idx += 1;
            continue;
        };
        let RangeKind::Function { funcs, with_ordinality: false } = &entry.kind else {
            idx += 1;
            continue;
        };
        if funcs.len() != 1 || entry.access.view.is_some() {
            idx += 1;
            continue;
        }
        let saved_notices = st.ctx.notices.borrow().len();
        let saved_used = st.ctx.functions.used.borrow().len();
        let saved_dep_funcs = st.dep_functions.len();
        let saved_dep_rels = st.dep_relations.len();
        let saved_unscanned = st.unscanned.len();
        let saved_view_access = st.view_access.len();
        let saved_stat_readers = st.stat_readers.len();
        let saved_depends_on_role = st.depends_on_role;
        let inlined = crate::inline::plan_range_function(st, funcs)?;
        let Some(plan) = inlined else {
            idx += 1;
            continue;
        };
        let rollback = |st: &mut PlannerState| {
            st.ctx.notices.borrow_mut().truncate(saved_notices);
            st.ctx.functions.used.borrow_mut().truncate(saved_used);
            st.dep_functions.truncate(saved_dep_funcs);
            st.dep_relations.truncate(saved_dep_rels);
            st.unscanned.truncate(saved_unscanned);
            st.view_access.truncate(saved_view_access);
            st.stat_readers.truncate(saved_stat_readers);
            st.depends_on_role = saved_depends_on_role;
        };
        let Some(mut exprs) = simple_inlined_outputs(st.ctx.env, &plan, &entry.columns) else {
            rollback(st);
            idx += 1;
            continue;
        };
        // Ensure every referenced level-0 range entry still exists in `cur.from` (and is not `rt`).
        let mut live_rts = Vec::new();
        for (pos, item) in cur.from.iter().enumerate() {
            if pos != idx {
                semijoin::ranges_of(item, &mut live_rts);
            }
        }
        let mut valid_refs = true;
        for e in &mut exprs {
            walk_expr(e, 0, &mut |x, depth| {
                if let ExprKind::Column(c) = &x.kind
                    && c.levels_up == depth && (c.rt_index == rt || !live_rts.contains(&c.rt_index)) {
                        valid_refs = false;
                        return Ok(true);
                    }
                Ok(false)
            })?;
        }
        // Refuse pull-up if any whole-row/system column or out-of-range attribute of `rt` is referenced.
        let mut bad_use = false;
        let mut probe = cur.clone();
        walk_select(&mut probe, 0, &mut |x, depth| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == depth
                && c.rt_index == rt
                && (c.attnum <= 0 || c.attnum as usize > exprs.len())
            {
                bad_use = true;
                return Ok(true);
            }
            Ok(false)
        })?;
        if !valid_refs || bad_use {
            rollback(st);
            idx += 1;
            continue;
        }
        let next = out.get_or_insert_with(|| sel.clone());
        next.from.remove(idx);
        walk_select(next, 0, &mut |x, depth| {
            let ExprKind::Column(c) = &x.kind else { return Ok(false) };
            if c.levels_up != depth || c.rt_index != rt {
                return Ok(false);
            }
            let Some(rep) = usize::try_from(c.attnum - 1).ok().and_then(|i| exprs.get(i)) else {
                return Ok(false);
            };
            *x = shift_levels_up(rep.clone(), depth)?;
            Ok(true)
        })?;
    }
    Ok(out)
}

/// Shift level-relative column references in `expr` outward by `by` query levels.
pub(super) fn shift_levels_up(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
    if by == 0 {
        return Ok(expr);
    }
    walk_expr(&mut expr, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind && c.levels_up >= depth {
            c.levels_up += by;
        }
        Ok(false)
    })?;
    Ok(expr)
}

/// Extract simplified outer-level expressions from an inlined range-function plan when it is a
/// plain FROM-less single-row `LogicalProject` over `ScanSource::OneRow`.
fn simple_inlined_outputs(
    env: &pgarbor_catalog::CatalogEnv,
    plan: &LogicalPlan,
    columns: &[pgarbor_sql::ir::RangeColumn],
) -> Option<Vec<BoundExpr>> {
    let LogicalNode::Project(p) = &plan.node else { return None };
    if p.has_srf || p.n_visible != columns.len() || p.exprs.len() != columns.len() || !p.input.rels.is_empty() {
        return None;
    }
    let LogicalNode::Scan(s) = &p.input.node else { return None };
    if !matches!(s.source, ScanSource::OneRow) || !s.quals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(columns.len());
    for (raw, col) in p.exprs.iter().zip(columns) {
        if raw.volatility() == Volatility::Volatile
            || raw.contains_srf()
            || raw.any(&mut |e| {
                matches!(
                    e.kind,
                    ExprKind::SubLink(_)
                        | ExprKind::SubPlan(_)
                        | ExprKind::Aggref(_)
                        | ExprKind::WindowFunc(_)
                        | ExprKind::Grouping(_)
                        | ExprKind::OuterRef(_)
                )
            })
        {
            return None;
        }
        let mut shifted = raw.clone();
        let mut ok = true;
        walk_expr(&mut shifted, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == depth {
                    ok = false;
                    return Ok(true);
                }
                if c.levels_up > depth {
                    c.levels_up -= 1;
                }
            }
            Ok(false)
        })
        .ok()?;
        if !ok {
            return None;
        }
        let collapsed = collapse_whole_row_field(env, shifted);
        if collapsed.ty.oid != col.ty.oid || (col.ty.typmod >= 0 && collapsed.ty.typmod != col.ty.typmod) {
            return None;
        }
        out.push(collapsed);
    }
    Some(out)
}

/// Convert one FROM tree item (leaf or explicit join) to a logical plan.
pub fn build_from_item(st: &mut PlannerState, entries: &[RangeEntry], item: &FromItem, extras: &ScanExtras) -> Result<LogicalPlan> {
    match item {
        FromItem::Range(rt_index) => {
            let scan = build_range_scan(st, entries, *rt_index, extras)?;
            let mut plan = scan_to_plan(st, entries, scan)?;
            crate::placeholder::add_to(entries, &mut plan);
            add_computed_spanning_semi_anti(entries, &mut plan);
            Ok(plan)
        }
        FromItem::Join(join_item) => {
            let left = build_from_item(st, entries, &join_item.left, extras)?;
            let right = build_from_item(st, entries, &join_item.right, extras)?;
            let lateral = item_is_lateral(entries, &join_item.right);
            let join_type = match join_item.kind {
                JoinKind::Inner => JoinType::Inner,
                JoinKind::Left => JoinType::Left,
                JoinKind::Right => JoinType::Right,
                JoinKind::Full => JoinType::Full,
                JoinKind::Semi => JoinType::Semi,
                JoinKind::Anti => JoinType::Anti,
            };
            let quals = match &join_item.quals {
                Some(on) if matches!(join_type, JoinType::Left | JoinType::Right | JoinType::Full | JoinType::Anti) => {
                    simplify::simplify_join_quals(st, simplify::split_conjuncts(on.clone()))?
                }
                Some(on) => simplify::simplify_quals(st, simplify::split_conjuncts(on.clone()))?,
                None => Vec::new(),
            };
            let (right, quals) = if matches!(join_type, JoinType::Semi | JoinType::Anti) { with_own_quals(st, right, quals)? } else { (right, quals) };
            let mut plan = make_join(st, left, right, join_type, quals, lateral);
            if join_type == JoinType::Inner
                && join_item.quals.is_none()
                && entries.iter().any(|e| match &e.kind {
                    RangeKind::Computed { members, .. } if members.len() >= 2 => {
                        members.len() == plan.rels.len() && members.iter().all(|m| plan.rels.contains(m))
                    }
                    _ => false,
                })
                && let LogicalNode::Join(j) = &mut plan.node
            {
                st.from_lists += 1;
                j.from_list = Some((st.from_lists, 0));
            }
            crate::placeholder::add_to(entries, &mut plan);
            add_computed_spanning_semi_anti(entries, &mut plan);
            Ok(plan)
        }
    }
}

fn add_computed_spanning_semi_anti(entries: &[RangeEntry], plan: &mut LogicalPlan) {
    fn collect(lp: &LogicalPlan, out: &mut Vec<u32>) {
        for &r in &lp.rels {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        match &lp.node {
            LogicalNode::Join(j) => {
                collect(&j.left, out);
                collect(&j.right, out);
            }
            LogicalNode::Filter(f) => collect(&f.input, out),
            _ => {}
        }
    }
    let mut all_rels = Vec::new();
    collect(plan, &mut all_rels);
    for (rt, entry) in (1u32..).zip(entries) {
        if let RangeKind::Computed { exprs, members } = &entry.kind
            && !exprs.is_empty()
            && !plan.rels.contains(&rt)
            && !members.is_empty()
            && members.iter().all(|m| all_rels.contains(m))
        {
            plan.rels.push(rt);
            plan.rels.sort_unstable();
        }
    }
}

/// FROM, then the target list (steps 2 and 6 of the module docs, plus WHERE/aggregation/windows).
pub(super) fn build_from_clause(st: &mut PlannerState, sel: &BoundSelect, extras: &ScanExtras) -> Result<LogicalPlan> {
    match sel.from.len() {
        0 => {
            let scan = LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            };
            let mut plan = scan_to_plan(st, &sel.range_table, scan)?;
            crate::placeholder::add_to(&sel.range_table, &mut plan);
            Ok(plan)
        }
        1 => build_from_item(st, &sel.range_table, &sel.from[0], extras),
        _ => {
            let mut items: Vec<LogicalPlan> = Vec::with_capacity(sel.from.len());
            for item in &sel.from {
                items.push(build_from_item(st, &sel.range_table, item, extras)?);
            }
            let items = merged_lists(st, &sel.range_table, items)?;
            let (mut plan, leftover) = join::order_join_tree(st, items, Vec::new())?;
            crate::placeholder::add_to(&sel.range_table, &mut plan);
            if leftover.is_empty() {
                Ok(plan)
            } else {
                pushdown::push_down_quals(st, plan, leftover)
            }
        }
    }
}

/// The items that came from the FROM list of one merged sub-query stay a list of their own, as its `FromExpr` does in
/// PostgreSQL, so that `from_collapse_limit` can keep them together.
fn merged_lists(st: &mut PlannerState, entries: &[RangeEntry], mut items: Vec<LogicalPlan>) -> Result<Vec<LogicalPlan>> {
    let mut lists: Vec<&Vec<u32>> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            RangeKind::Computed { members, .. } => Some(members),
            _ => None,
        })
        .collect();
    // Inner lists first.
    lists.sort_by_key(|members| members.len());
    for members in lists {
        let inside = |p: &LogicalPlan| !p.rels.is_empty() && p.rels.iter().all(|r| members.contains(r));
        let Some(start) = items.iter().position(inside) else { continue };
        let count = items.iter().skip(start).take_while(|p| inside(p)).count();
        if count < 2 || count == items.len() {
            continue;
        }
        let part: Vec<LogicalPlan> = items.drain(start..start + count).collect();
        let (plan, _) = join::order_join_tree(st, part, Vec::new())?;
        items.insert(start, plan);
    }
    Ok(items)
}

/// Sorted union of two range-table index lists.
fn merge_rels(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut v: Vec<u32> = a.iter().chain(b.iter()).copied().collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// True when some range entry under `item` is LATERAL (it may reference earlier FROM items).
fn item_is_lateral(entries: &[RangeEntry], item: &FromItem) -> bool {
    match item {
        FromItem::Range(rt_index) => match entry_at(entries, *rt_index) {
            Ok(entry) => entry.lateral,
            Err(_) => false,
        },
        FromItem::Join(join_item) => item_is_lateral(entries, &join_item.left) || item_is_lateral(entries, &join_item.right),
    }
}

/// Join node over two planned inputs: `vars` and `out` are `left ++ right`, `rels` the union.
fn make_join(
    st: &PlannerState,
    left: LogicalPlan,
    right: LogicalPlan,
    join_type: JoinType,
    mut quals: Vec<BoundExpr>,
    lateral: bool,
) -> LogicalPlan {
    crate::planner::drop_join_null_tests(st, &left, &right, &mut quals);
    let (mut rels, mut vars, mut out) = (left.rels.clone(), left.vars.clone(), left.out.clone());
    // Semijoins and antijoins return the rows of their left side.
    if !matches!(join_type, JoinType::Semi | JoinType::Anti) {
        rels = merge_rels(&left.rels, &right.rels);
        vars.extend(right.vars.iter().cloned());
        out.extend(right.out.iter().cloned());
    }
    let level = st.current_level();
    LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin {
            join_type,
            left,
            right,
            quals,
            lateral,
            above: None,
            from_list: None,
        })),
        vars,
        out,
        rels,
        level,
    }
}
