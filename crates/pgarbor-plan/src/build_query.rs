//! Query block builders, projection/grouping key shaping, expression folding, and row locking
//! for [`super`].
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::walk_expr;
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, DistinctSpec, ExprKind, FromItem, QueryBody,
    RangeEntry, RangeKind, SetOpBody,
};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::catalog_data::Volatility;

use super::build_scan::secured_table;
use super::{
    build_select, entry_at, in_level, internal, note_merged, note_tables, output_cols, range_names,
    simplify_rows, FIRST_NORMAL_OID,
};
use crate::context::PlannerState;
use crate::logical::{LockedTable, LogicalLockRows, LogicalNode, LogicalPlan, LogicalProject, LogicalScan, ScanSource};
use crate::plan::OutCol;
use crate::row_marks;
use crate::setop;
use crate::simplify;
use crate::sort_limit;

/// Copy of `sel` whose target list, HAVING and window expressions are constant-folded.
pub(super) fn simplify_select_exprs(st: &mut PlannerState, sel: &BoundSelect) -> Result<BoundSelect> {
    let mut out = sel.clone();
    // What is read above the grouping, as written and as folded.
    let mut grouped: Vec<(BoundExpr, BoundExpr)> = Vec::new();
    for t in sel.group_by.exprs.iter().filter_map(|&i| sel.target_list.get(i)) {
        let constant = !t.expr.any(&mut |x| matches!(x.kind, ExprKind::Column(_)));
        // A constant is never absent but in a grouping set, and only one that was not written as such keeps its value.
        let pulled = sel.group_by.sets.is_some() && st.pulled_grouping_keys.contains(&t.expr);
        if matches!(t.expr.kind, ExprKind::Column(_) | ExprKind::Const(_)) || (constant && !pulled) {
            continue;
        }
        let folded = simplify::simplify_expr(st, t.expr.clone())?;
        if !matches!(folded.kind, ExprKind::Column(_) | ExprKind::Const(_)) {
            st.grouped_values.push(folded.clone());
        }
        grouped.push((t.expr.clone(), folded));
    }
    // A written form that folds to something else is replaced first, or folding what is over it would reach into it.
    let changed: Vec<(BoundExpr, BoundExpr)> = grouped.into_iter().filter(|(written, folded)| written != folded).collect();
    let marker = |i: usize, ty| BoundExpr::column(1, 0, crate::index::unread_attnum(i16::try_from(i + 2).unwrap_or(i16::MAX)), ty);
    let fold = |st: &mut PlannerState, mut e: BoundExpr| -> Result<BoundExpr> {
        expand_values_whole_row_null_tests(&out.range_table, &mut e);
        if !changed.iter().any(|(written, _)| e != *written && e.any(&mut |x| x == written)) {
            return simplify::simplify_expr(st, e);
        }
        walk_expr(&mut e, 0, &mut |x, depth| {
            let found = changed.iter().position(|(written, _)| depth == 0 && x == written);
            if let Some(i) = found {
                *x = marker(i, x.ty);
            }
            Ok(found.is_some())
        })?;
        let mut e = simplify::simplify_expr(st, e)?;
        walk_expr(&mut e, 0, &mut |x, _| {
            let found = changed.iter().enumerate().find(|(i, _)| *x == marker(*i, x.ty));
            if let Some((_, (_, folded))) = found {
                *x = folded.clone();
            }
            Ok(found.is_some())
        })?;
        Ok(e)
    };
    for t in out.target_list.iter_mut() {
        t.expr = fold(st, t.expr.clone())?;
    }
    if let Some(h) = out.having.take() {
        out.having = Some(fold(st, h)?);
    }
    for w in out.windows.iter_mut() {
        for e in w.partition_by.iter_mut() {
            *e = simplify::simplify_expr(st, e.clone())?;
        }
        for k in w.order_by.iter_mut() {
            k.expr = simplify::simplify_expr(st, k.expr.clone())?;
        }
    }
    Ok(out)
}

/// Expand whole-row references to `FROM (VALUES ...)` inside `IS [NOT] NULL` into `ROW(...)`
/// so `simplify::split_row_test` breaks them into per-field tests matching PG 18.7 (bug #14235).
fn expand_values_whole_row_null_tests(range_table: &[RangeEntry], e: &mut BoundExpr) {
    if let ExprKind::NullTest(nt) = &mut e.kind
        && nt.row_semantics
            && let ExprKind::Column(c) = &nt.arg.kind
            && c.levels_up == 0
            && c.attnum == 0
            && let Some(entry) = c.rt_index.checked_sub(1).and_then(|i| range_table.get(i as usize))
            && matches!(entry.kind, RangeKind::Values { .. })
            && !entry.columns.is_empty()
        {
            let args: Vec<BoundExpr> = (1i16..)
                .zip(&entry.columns)
                .map(|(attnum, col)| BoundExpr::column(0, c.rt_index, attnum, col.ty))
                .collect();
            let names: Vec<String> = entry.columns.iter().map(|col| col.name.clone()).collect();
            let row = pgarbor_sql::ir::RowExpr { args, names, explicit_cast: false, join_alias: None, version: None };
            nt.arg = BoundExpr::new(ExprKind::Row(Box::new(row)), nt.arg.ty);
        }
    e.for_each_child_mut(&mut |child| expand_values_whole_row_null_tests(range_table, child));
}

pub(super) fn build_select_block(st: &mut PlannerState, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    let pushed = push_order_by_into_union_all(sel, q);
    let (sel, q) = match &pushed {
        Some((s, qq)) => (s, qq),
        None => (sel, q),
    };
    let names = range_names(&sel.range_table);
    in_level(st, names, |st| {
        note_tables(st, &sel.range_table);
        note_merged(st, q)?;
        let projected = build_select(st, sel, q)?;
        let plan = sort_limit::build_sort_limit_distinct(st, projected, Some(sel), q)?;
        finish_output(st, plan, q)
    })
}

/// Push computed `ORDER BY` expressions over a simple `UNION ALL` subquery down into each leaf
/// branch as a resjunk column so `setop`/`append` can plan `Merge Append` (e.g. `inherit:1793`:
/// `SELECT 1 - id AS c FROM (SELECT id FROM matest3 t1 UNION ALL SELECT id * 2 FROM matest3 t2) ss ORDER BY c`).
pub(super) fn push_order_by_into_union_all(sel: &BoundSelect, q: &BoundQuery) -> Option<(BoundSelect, BoundQuery)> {
    if q.order_by.is_empty()
        || !q.locking.is_empty()
        || sel.where_.is_some()
        || sel.having.is_some()
        || !sel.group_by.exprs.is_empty()
        || sel.group_by.sets.is_some()
        || sel.has_aggs
        || sel.has_windows
        || sel.has_target_srfs
        || sel.distinct != DistinctSpec::None
        || sel.from.len() != 1
        || !matches!(sel.from.first(), Some(FromItem::Range(1)))
    {
        return None;
    }
    let entry = sel.range_table.first()?;
    let RangeKind::Subquery { query: sub_q } = &entry.kind else {
        return None;
    };
    if !sub_q.ctes.is_empty()
        || !sub_q.order_by.is_empty()
        || sub_q.limit.is_some()
        || sub_q.offset.is_some()
        || !sub_q.locking.is_empty()
        || !matches!(&sub_q.body, QueryBody::SetOp(b) if b.op == pgarbor_sql::ir::SetOpKind::Union && b.all)
    {
        return None;
    }
    fn pure_expr(e: &BoundExpr) -> bool {
        !e.contains_sublink()
            && !crate::cte::expr_volatile(e)
            && !e.contains_srf()
            && !e.any(&mut |x| matches!(&x.kind, ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::SubPlan(_)))
    }
    fn check_union_branches(q: &BoundQuery, width: usize) -> bool {
        if !q.ctes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() || !q.locking.is_empty() {
            return false;
        }
        match &q.body {
            QueryBody::SetOp(b) if b.op == pgarbor_sql::ir::SetOpKind::Union && b.all => {
                check_union_branches(&b.left, width) && check_union_branches(&b.right, width)
            }
            QueryBody::Select(s) => {
                s.distinct == DistinctSpec::None
                    && s.group_by.exprs.is_empty()
                    && s.group_by.sets.is_none()
                    && s.having.is_none()
                    && !s.has_aggs
                    && !s.has_windows
                    && !s.has_target_srfs
                    && !s.has_sublinks
                    && s.target_list.iter().filter(|t| !t.junk).count() == width
                    && s.target_list.iter().filter(|t| !t.junk).all(|t| pure_expr(&t.expr))
            }
            _ => false,
        }
    }
    let width = sub_q.output.len();
    if width == 0 || !check_union_branches(sub_q, width) {
        return None;
    }
    let mut to_push: Vec<(usize, BoundExpr)> = Vec::new();
    for key in &q.order_by {
        if key.using_op.is_some() {
            return None;
        }
        let target = sel.target_list.get(key.target_idx)?;
        let bare = strip_relabel(&target.expr);
        if matches!(&bare.kind, ExprKind::Column(_) | ExprKind::Const(_)) {
            continue;
        }
        if !pure_expr(&target.expr) {
            continue;
        }
        let only_sub = !target.expr.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => {
                c.levels_up != 0
                    || c.rt_index != 1
                    || usize::try_from(c.attnum).ok().is_none_or(|n| n == 0 || n > width)
            }
            _ => false,
        });
        if only_sub && !to_push.iter().any(|(_, e)| e == &target.expr) {
            to_push.push((key.target_idx, target.expr.clone()));
        }
    }
    if to_push.is_empty() {
        return None;
    }
    fn append_to_union(q: &mut BoundQuery, pushed: &[BoundExpr]) -> bool {
        match &mut q.body {
            QueryBody::SetOp(b) => {
                if !append_to_union(&mut b.left, pushed) || !append_to_union(&mut b.right, pushed) {
                    return false;
                }
                for e in pushed {
                    b.types.push(e.ty);
                    if !b.collations.is_empty() {
                        b.collations.push(e.collation);
                    }
                    q.output.push(pgarbor_sql::ir::OutputColumn {
                        name: "?column?".to_string(),
                        ty: e.ty,
                        origin: None,
                    });
                }
                true
            }
            QueryBody::Select(s) => {
                let visible: Vec<BoundExpr> = s.target_list.iter().filter(|t| !t.junk).map(|t| t.expr.clone()).collect();
                let mut extra = Vec::with_capacity(pushed.len());
                for e in pushed {
                    let mapped = e.clone().transform(&mut |x: BoundExpr| match &x.kind {
                        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 => {
                            let idx = usize::try_from(c.attnum - 1).map_err(|_| internal("union push col"))?;
                            let rep = visible.get(idx).cloned().ok_or_else(|| internal("union push oob"))?;
                            Ok(if x.collation != 0 { rep.collated(x.collation) } else { rep })
                        }
                        _ => Ok(x),
                    });
                    let Ok(mapped) = mapped else { return false };
                    extra.push(pgarbor_sql::ir::TargetEntry {
                        expr: mapped,
                        name: "?column?".to_string(),
                        junk: false,
                        origin: None,
                    });
                }
                // Insert before any trailing junk entries so visible count matches SetOp width.
                let first_junk = s.target_list.iter().position(|t| t.junk).unwrap_or(s.target_list.len());
                s.target_list.splice(first_junk..first_junk, extra);
                for e in pushed {
                    q.output.push(pgarbor_sql::ir::OutputColumn {
                        name: "?column?".to_string(),
                        ty: e.ty,
                        origin: None,
                    });
                }
                true
            }
            pgarbor_sql::ir::QueryBody::Values(_) => false,
        }
    }
    let pushed_exprs: Vec<BoundExpr> = to_push.iter().map(|(_, e)| e.clone()).collect();
    let mut new_sub = (**sub_q).clone();
    if !append_to_union(&mut new_sub, &pushed_exprs) {
        return None;
    }
    let mut new_sel = sel.clone();
    let mut new_q = q.clone();
    let RangeKind::Subquery { query } = &mut new_sel.range_table[0].kind else {
        return None;
    };
    **query = new_sub;
    let mut remap_idx: Vec<(usize, usize)> = Vec::with_capacity(to_push.len());
    for (next_attnum, (orig_idx, expr)) in (width as i16 + 1..).zip(to_push) {
        new_sel.range_table[0].columns.push(pgarbor_sql::ir::RangeColumn {
            name: "?column?".to_string(),
            ty: expr.ty,
            dropped: false,
            mark: Default::default(),
        });
        let junk_idx = new_sel.target_list.len();
        new_sel.target_list.push(pgarbor_sql::ir::TargetEntry {
            expr: BoundExpr::column(0, 1, next_attnum, expr.ty).collated(expr.collation),
            name: "?column?".to_string(),
            junk: true,
            origin: None,
        });
        remap_idx.push((orig_idx, junk_idx));
    }
    for key in &mut new_q.order_by {
        if let Some((_, junk_idx)) = remap_idx.iter().find(|(orig, _)| *orig == key.target_idx) {
            key.target_idx = *junk_idx;
        }
    }
    Some((new_sel, new_q))
}

pub(super) fn build_values_block(st: &mut PlannerState, bv: &BoundValues, q: &BoundQuery) -> Result<LogicalPlan> {
    // As the body of a view or sub-query the list is a range table entry of its own to EXPLAIN, beside the sub-query's.
    let names = match st.range_names.is_empty() {
        true => Vec::new(),
        false => vec![("*VALUES*".to_string(), (1..=bv.types.len()).map(|n| format!("column{n}")).collect())],
    };
    in_level(st, names, |st| {
        note_merged(st, q)?;
        let rows = simplify_rows(st, &bv.rows)?;
        let vars: Vec<BoundExpr> = bv
            .types
            .iter()
            .enumerate()
            .map(|(i, ty)| BoundExpr::column(0, 0, (i + 1) as i16, *ty))
            .collect();
        let out: Vec<OutCol> = bv
            .types
            .iter()
            .enumerate()
            .map(|(i, ty)| OutCol {
                name: format!("column{}", i + 1),
                ty: *ty,
            })
            .collect();
        let level = st.current_level();
        let scan = LogicalScan {
            rt_index: 0,
            source: ScanSource::Values { rows },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        };
        let plan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan)),
            vars,
            out,
            rels: Vec::new(),
            level,
        };
        let plan = sort_limit::build_sort_limit_distinct(st, plan, None, q)?;
        finish_output(st, plan, q)
    })
}

pub(super) fn build_setop_block(st: &mut PlannerState, body: &SetOpBody, q: &BoundQuery) -> Result<LogicalPlan> {
    in_level(st, Vec::new(), |st| {
        let level = st.current_level();
        st.setop_levels.push(level);
        note_merged(st, q)?;
        let mut plan = setop::build_setop(st, body)?;
        // The set-operation node itself belongs to this block (its children carry their own levels).
        plan.level = st.current_level();
        let plan = sort_limit::build_sort_limit_distinct(st, plan, None, q)?;
        finish_output(st, plan, q)
    })
}

/// Make the top plan of a query block expose exactly the query's visible output and carry its final
/// names/types. Sort/limit/distinct already dropped junk entries; a wider plan gets a defensive
/// projection over its first `output.len()` slots.
fn finish_output(st: &PlannerState, mut plan: LogicalPlan, q: &BoundQuery) -> Result<LogicalPlan> {
    let width = q.output.len();
    if plan.vars.len() < width {
        return Err(internal("query plan produces fewer columns than its output"));
    }
    if plan.vars.len() > width {
        let exprs: Vec<BoundExpr> = plan.vars[..width].to_vec();
        let rels = plan.rels.clone();
        let level = st.current_level();
        let project = LogicalProject {
            input: plan,
            exprs: exprs.clone(),
            n_visible: width,
            has_srf: false,
        };
        plan = LogicalPlan {
            node: LogicalNode::Project(Box::new(project)),
            vars: exprs,
            out: Vec::new(),
            rels,
            level,
        };
    }
    plan.out = output_cols(q);
    Ok(plan)
}

/// The rows the aggregate takes (PG `make_group_input_target`): where a grouping key has to be computed, a projection below
/// it returns the keys first, in the order of the target list, and then the columns the other expressions read. The
/// aggregate finds each key there by structural equality. A set-returning function or a sub-select in a key runs there,
/// once per row.
pub(super) fn compute_group_keys(st: &PlannerState, input: LogicalPlan, sel: &BoundSelect) -> LogicalPlan {
    let mut order = sel.group_by.exprs.clone();
    order.sort_unstable();
    let keys: Vec<BoundExpr> = order.iter().filter_map(|&idx| sel.target_list.get(idx)).map(|entry| entry.expr.clone()).collect();
    let level = st.current_level();
    let computed = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) => c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)),
        ExprKind::Const(_) => false,
        _ => true,
    };
    // An expression over values of merged sub-queries is computed where those are ([`crate::placeholder`]).
    let over_values = |e: &BoundExpr| {
        !matches!(e.kind, ExprKind::Column(_))
            && e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index))))
    };
    if keys.iter().any(over_values) {
        let added = keys.into_iter().filter(|e| e.contains_srf() || e.contains_sublink());
        return append_columns(input, added.collect());
    }
    if !keys.iter().any(computed) {
        return input;
    }
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(keys.len() + input.vars.len());
    for e in keys.into_iter().chain(input.vars.iter().cloned()) {
        if !matches!(e.kind, ExprKind::Const(_)) && !exprs.contains(&e) {
            exprs.push(e);
        }
    }
    projection(input, exprs)
}

/// `input` with the expressions `added` that it does not compute already as further columns.
pub(crate) fn append_columns(input: LogicalPlan, added: Vec<BoundExpr>) -> LogicalPlan {
    let mut exprs = input.vars.clone();
    for e in added {
        if !exprs.contains(&e) {
            exprs.push(e);
        }
    }
    if exprs.len() == input.vars.len() {
        return input;
    }
    projection(input, exprs)
}

/// `input` returning `exprs`.
fn projection(input: LogicalPlan, exprs: Vec<BoundExpr>) -> LogicalPlan {
    let has_srf = exprs.iter().any(|e| crate::srf_cost::makes_set(e, &input.vars));
    let out = exprs
        .iter()
        .map(|e| match input.vars.iter().position(|v| v == e).and_then(|i| input.out.get(i)) {
            Some(col) => col.clone(),
            None => OutCol { name: "?column?".into(), ty: e.ty },
        })
        .collect();
    let (rels, level, n_visible) = (input.rels.clone(), input.level, exprs.len());
    LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject { input, exprs: exprs.clone(), n_visible, has_srf })),
        vars: exprs,
        out,
        rels,
        level,
    }
}

/// Step 6: `LogicalProject` over every target entry (junk entries last).
pub(super) fn project_targets(st: &mut PlannerState, input: LogicalPlan, sel: &BoundSelect) -> Result<LogicalPlan> {
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(sel.target_list.len());
    let mut out: Vec<OutCol> = Vec::with_capacity(sel.target_list.len());
    for target in &sel.target_list {
        let mut raw = target.expr.clone();
        expand_values_whole_row_null_tests(&sel.range_table, &mut raw);
        let expr = simplify::simplify_expr(st, raw)?;
        out.push(OutCol {
            name: target.name.clone(),
            ty: expr.type_id(),
        });
        exprs.push(expr);
    }
    // PG keeps the keys of every window as resjunk entries, ORDER BY before PARTITION BY
    // (`transformWindowDefinitions`). Nothing reads them, so only a plan that lists its outputs has them.
    if st.ctx.options.verbose {
        for w in &sel.windows {
            for key in w.order_by.iter().map(|k| &k.expr).chain(&w.partition_by) {
                let key = simplify::simplify_expr(st, key.clone())?;
                // Evaluating a volatile key once more would change what EXPLAIN ANALYZE measures.
                if !exprs.contains(&key) && key.volatility() != Volatility::Volatile {
                    out.push(OutCol { name: "?column?".into(), ty: key.type_id() });
                    exprs.push(key);
                }
            }
        }
    }
    let n_visible = sel.visible_targets().count();
    let rels = input.rels.clone();
    let level = st.current_level();
    // Sets that are grouping or window values are columns of the input by now.
    let has_srf = sel.has_target_srfs && exprs.iter().any(|e| crate::srf_cost::makes_set(e, &input.vars));
    Ok(LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject {
            input,
            exprs: exprs.clone(),
            n_visible,
            has_srf,
        })),
        vars: exprs,
        out,
        rels,
        level,
    })
}

/// OID of `pg_class`, whose rows are known by their `oid` column, not by a row id.
pub(crate) const PG_CLASS: u32 = 1259;

/// Range-table indexes that must carry a row-id slot: the tables among the entries that the locking clauses name
/// ([`row_marks::spread`]), plus non-locked base tables referenced in the same query (`ROW_MARK_REFERENCE` for EPQ).
pub(super) fn rowid_range_indexes(sel: &BoundSelect, q: &BoundQuery) -> Vec<u32> {
    let is_table = |rt: &u32| {
        entry_at(&sel.range_table, *rt).is_ok_and(|e| {
            matches!(e.kind, RangeKind::Relation { oid, .. } if oid != PG_CLASS) || e.access.rls_wrapper
        })
    };
    let mut out: Vec<u32> = q.locking.iter().flat_map(|clause| clause.of.iter().copied()).filter(is_table).collect();
    if !q.locking.is_empty() {
        for rt in row_marks::ranges(&sel.from) {
            if !out.contains(&rt) && is_table(&rt) {
                out.push(rt);
            }
        }
    }
    out
}

/// Range-table indexes of the `pg_class` entries that the locking clauses name.
pub(super) fn locked_class_indexes(sel: &BoundSelect, q: &BoundQuery) -> Vec<u32> {
    let is_class = |rt: &u32| entry_at(&sel.range_table, *rt).is_ok_and(|e| matches!(e.kind, RangeKind::Relation { oid, .. } if oid == PG_CLASS));
    q.locking.iter().flat_map(|clause| clause.of.iter().copied()).filter(is_class).collect()
}

/// Lock the tables that the locking clauses name; a sub-select has clauses of its own.
pub(super) fn wrap_lock_rows(plan: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    let mut tables: Vec<LockedTable> = Vec::new();
    for clause in &q.locking {
        for &rt_index in &clause.of {
            let entry = entry_at(&sel.range_table, rt_index)?;
            let secured = secured_table(entry, rt_index)?.map(|(table, _)| table);
            let entry = secured.as_ref().unwrap_or(entry);
            if let RangeKind::Relation { oid, .. } = &entry.kind {
                // Of the system catalogs only the rows of `pg_class` can be locked: they have a key to lock.
                if *oid < FIRST_NORMAL_OID && *oid != PG_CLASS {
                    return Err(PgError::unimplemented("PLN-01", "FOR UPDATE/SHARE on a system catalog"));
                }
                let (strength, wait, check_as) = (clause.strength, clause.wait, entry.access.check_as);
                tables.push(LockedTable { table: *oid, rt_index, strength, wait, check_as });
            }
        }
    }
    if tables.is_empty() {
        return Ok(plan);
    }
    let (vars, out, rels, level) = (plan.vars.clone(), plan.out.clone(), plan.rels.clone(), plan.level);
    let node = LogicalNode::LockRows(Box::new(LogicalLockRows { input: plan, tables, barrier: false }));
    Ok(LogicalPlan { node, vars, out, rels, level })
}
