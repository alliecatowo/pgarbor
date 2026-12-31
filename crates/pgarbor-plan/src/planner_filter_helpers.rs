//! Dummy-result, row-locking, and scan-node helpers (split from `planner_filter.rs`).
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::oids;

use crate::context::PlannerState;
use crate::logical::{LockedTable, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::{
    CteBodyPlan, JoinType, LockRowsNode, LockTarget, NodeKind, PlanNode, ResultNode, SortKeySpec,
    TableRef, UnscannedRelation,
};
use crate::{cost, qual_order};

/// PostgreSQL's dummy relation: a `Result` with `One-Time Filter: false` that keeps the replaced
/// node's output layout, so the nodes above resolve their columns as before.
pub(crate) fn dummy_result(st: &mut PlannerState, node: PlanNode) -> PlanNode {
    crate::unscanned::require_scans(st, &node);
    let exprs: Vec<BoundExpr> = node.out.iter().map(|c| BoundExpr::null(c.ty)).collect();
    let mut unscanned = Vec::new();
    unscanned_relations(&node, &mut unscanned);
    let kind = NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned });
    let level = node.vars_level();
    let mut dummy = st.new_node(kind, node.out);
    dummy.level = level;
    dummy.vars = node.vars;
    dummy.est.rows = 0.0;
    dummy.est.width = node.est.width;
    dummy
}

/// The relations the scans under `node` would have opened.
pub(crate) fn unscanned_relations(node: &PlanNode, out: &mut Vec<UnscannedRelation>) {
    let scan = |table: &TableRef, is_virtual| UnscannedRelation { table: table.clone(), is_virtual };
    match &node.kind {
        NodeKind::SeqScan(n) => out.push(scan(&n.table, false)),
        NodeKind::IndexScan(n) => out.push(scan(&n.table, false)),
        NodeKind::BitmapHeapScan(n) => out.push(scan(&n.table, false)),
        NodeKind::VirtualScan(n) => out.push(scan(&n.table, true)),
        NodeKind::ForeignScan(n) => out.push(scan(&n.table, false)),
        NodeKind::Result(n) => out.extend(n.unscanned.iter().cloned()),
        _ => {}
    }
    node.children().into_iter().for_each(|child| unscanned_relations(child, out));
}

/// `FOR UPDATE` / `FOR SHARE`: the input is passed through; each locked table's rowid slot is located
/// in the input layout.
pub(crate) fn lock_rows_node(st: &mut PlannerState, tables: &[LockedTable], child: PlanNode) -> Result<PlanNode> {
    let mut targets = Vec::with_capacity(tables.len());
    for LockedTable { table, rt_index, strength, wait, check_as } in tables {
        // A foreign row has no identity, and its wrapper takes no lock (PG `ROW_MARK_COPY`).
        if st.ctx.env.snapshot().relation(*table).is_some_and(|r| r.kind == pgarbor_catalog::RelKind::ForeignTable) {
            continue;
        }
        // A row of `pg_class` is known by its `oid`, its first column.
        let found = if *table == crate::build::PG_CLASS {
            let oid = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.rt_index == *rt_index && c.attnum == 1);
            child.vars.iter().position(oid).map(|slot| slot as u32)
        } else {
            find_rowid_slot(&child, *rt_index)
        };
        match found {
            Some(rowid_slot) => {
                let system = crate::build_dml::target_system(&child.vars, 0, *rt_index);
                let inherited = st.is_inherit_scan(st.cur_level, *rt_index);
                let start = match *table {
                    crate::build::PG_CLASS => rowid_slot,
                    _ => first_column_slot(st, &child, *table, rowid_slot)?,
                };
                targets.push(LockTarget {
                    table_oid: *table,
                    rowid_slot,
                    start,
                    system,
                    inherited,
                    strength: *strength,
                    wait: *wait,
                    check_as: *check_as,
                });
            }
            None => {
                return Err(PgError::internal(format!(
                    "row identity of range entry {rt_index} is not available for row locking"
                )))
            }
        }
    }
    let est = child.est;
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let out = child.out.clone();
    let kind = NodeKind::LockRows(Box::new(LockRowsNode {
        input: child,
        targets,
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// The slot of a locked table's first column: its columns, then perhaps system columns, come before the row identity.
fn first_column_slot(st: &PlannerState, node: &PlanNode, table: pgarbor_common::Oid, rowid_slot: u32) -> Result<u32> {
    let columns = st.ctx.env.snapshot().relation(table).map(|r| r.columns.len());
    let before = node.vars.get(..rowid_slot as usize).unwrap_or_default();
    let system = |v: &&BoundExpr| matches!(&v.kind, ExprKind::Column(c) if (-6..0).contains(&c.attnum));
    columns
        .and_then(|n| before.len().checked_sub(n + before.iter().rev().take_while(system).count()))
        .and_then(|slot| u32::try_from(slot).ok())
        .ok_or_else(|| PgError::internal(format!("columns of table {table} are not available for row locking")))
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Output width estimate of a node with `lp`'s slots using catalog lengths where available.
pub(in crate::planner) fn width_of(lp: &LogicalPlan) -> u32 {
    cost::output_width(&lp.out)
}

/// Estimated rows of a leaf scan after its (processed) quals.
pub(in crate::planner) fn scan_rows(st: &PlannerState, scan: &LogicalScan, quals: &[BoundExpr]) -> Result<f64> {
    let tuples = cost::table_rows(st, scan)?;
    let mut rows = tuples;
    for q in quals {
        rows *= match uncounted_equality(st, scan, q, tuples) {
            Some(share) => share,
            None => cost::selectivity(q)?,
        };
    }
    Ok(rows.round().max(1.0))
}

/// The share of `column = value` or `column <> value` over a column nothing counted: PostgreSQL's
/// `get_variable_numdistinct` takes each row of a relation with fewer than `DEFAULT_NUM_DISTINCT` (200) rows,
/// and each row of a VALUES list, to hold its own value. `None` leaves the defaults.
fn uncounted_equality(st: &PlannerState, scan: &LogicalScan, q: &BoundExpr, tuples: f64) -> Option<f64> {
    let ExprKind::Op(o) = &q.kind else { return None };
    let [a, b] = o.args.as_slice() else { return None };
    let column = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && e.ty.oid != oids::BOOL);
    let applies = match &scan.source {
        ScanSource::Values { .. } => true,
        // PostgreSQL follows a CTE's column into its query, to the statistics of a table if it comes from one
        // (`examine_simple_variable`): only a VALUES list is known to have none.
        ScanSource::Cte { cte_id } => tuples < 200.0 && st.ctes.get(*cte_id as usize).is_some_and(|c| {
            matches!(&c.body, CteBodyPlan::Query(p) if matches!(p.kind, NodeKind::ValuesScan(_)))
        }),
        ScanSource::Function { .. } => tuples < 200.0,
        _ => false,
    };
    let other = match (column(a), column(b)) {
        (true, false) => b,
        (false, true) => a,
        _ => return None,
    };
    if !applies || !matches!(other.kind, ExprKind::Const(_) | ExprKind::Param(_)) {
        return None;
    }
    let one = 1.0 / tuples.max(1.0);
    match o.op.name.as_str() {
        "=" => Some(one),
        "<>" => Some(1.0 - one),
        _ => None,
    }
}

/// A leaf scan node that reads its own rows (layout and bind-time vars from `lp`), with the quals
/// already stored in `kind`.
/// The name of range table entry `rt_index` of the query level being planned.
pub(in crate::planner) fn range_alias(st: &PlannerState, rt_index: u32) -> String {
    let names = st.range_names.get(st.cur_level as usize);
    let entry = names.and_then(|names| names.get((rt_index as usize).checked_sub(1)?));
    entry.map(|(alias, _)| alias.clone()).unwrap_or_default()
}

pub(in crate::planner) fn scan_node(st: &PlannerState, lp: &LogicalPlan, kind: NodeKind, shape: &str, rows: f64) -> Result<PlanNode> {
    let est = cost::cost_node(shape, rows, width_of(lp), &[])?;
    let mut node = st.new_node(kind, lp.out.clone());
    node.vars = lp.vars.clone();
    node.est = est;
    Ok(node)
}

/// A scan of rows that no table holds (PostgreSQL `cost_functionscan`, `cost_valuesscan`, `cost_ctescan`):
/// `once` is paid before the first row, `fetch` and the conditions for each row read.
pub(in crate::planner) fn rows_node(st: &PlannerState, scan: &LogicalScan, lp: &LogicalPlan, kind: NodeKind, rows: f64, fetch: f64, once: f64) -> Result<PlanNode> {
    let mut node = scan_node(st, lp, kind, "result", rows)?;
    let test = scan.quals.iter().map(|q| qual_order::per_row(st.ctx.env, &st.subplans, q)).sum::<f64>();
    let tuples = cost::table_rows(st, scan)?;
    node.est.startup_cost = once;
    // Summed in PostgreSQL's order, so that a cost that ends in a half prints alike.
    let each = if fetch > cost::cpu_tuple_cost() * 1.5 { cost::cpu_tuple_cost() + (cost::cpu_tuple_cost() + test * cost::cpu_operator_cost()) } else { fetch + test * cost::cpu_operator_cost() };
    node.est.total_cost = once + tuples * each;
    Ok(node)
}

/// Fill the layout of a node built by another module when it left it empty.
pub(in crate::planner) fn fill_layout(node: &mut PlanNode, lp: &LogicalPlan) {
    if node.vars.is_empty() {
        node.vars = lp.vars.clone();
    }
    if node.out.is_empty() {
        node.out = lp.out.clone();
    }
}

/// Keys of `keys` (over the input's terms) that are some `exprs[i]`, rewritten to `outs[i]`. The result
/// is the longest prefix whose keys all survive the projection.
pub(in crate::planner) fn map_ordering(keys: &[SortKeySpec], exprs: &[BoundExpr], outs: &[BoundExpr]) -> Vec<SortKeySpec> {
    let mut result = Vec::new();
    for key in keys {
        let mapped = exprs.iter().position(|e| key.orders(e)).and_then(|i| outs.get(i));
        match mapped {
            Some(out) => {
                let mut k = key.clone();
                k.expr = out.clone();
                result.push(k);
            }
            None => break,
        }
    }
    result
}

/// The rowid slot of range entry `rt` in the output row of `node`, if `node` exposes it.
/// Scans with rowids put it after the table's columns; joins concatenate outer ++ inner (only the outer side survives
/// Semi/Anti joins); row-preserving nodes pass it through.
fn find_rowid_slot(node: &PlanNode, rt: u32) -> Option<u32> {
    let rowid_scan = match &node.kind {
        NodeKind::SeqScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::ForeignScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::IndexScan(s) => s.with_rowid.then_some(s.system.len()),
        NodeKind::BitmapHeapScan(s) => s.with_rowid.then_some(s.system.len()),
        _ => None,
    };
    if let Some(after) = rowid_scan {
        let of_rt = matches!(node.vars.first().map(|v| &v.kind), Some(ExprKind::Column(c)) if c.levels_up == 0 && c.rt_index == rt);
        if !of_rt {
            return None;
        }
        return node.width().checked_sub(1 + after).map(|w| w as u32);
    }
    match &node.kind {
        NodeKind::Filter(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::LockRows(_)
        | NodeKind::BindCtes(_)
        | NodeKind::Memoize(_)
        | NodeKind::Materialize(_) => node.children().first().and_then(|c| find_rowid_slot(c, rt)),
        NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
            let join_type = match &node.kind {
                NodeKind::NestedLoop(j) => j.join_type,
                NodeKind::HashJoin(j) => j.join_type,
                NodeKind::MergeJoin(j) => j.join_type,
                _ => return None,
            };
            let children = node.children();
            if children.len() != 2 {
                return None;
            }
            let outer = children[0];
            if let Some(slot) = find_rowid_slot(outer, rt) {
                return Some(slot);
            }
            if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                return None;
            }
            find_rowid_slot(children[1], rt).map(|slot| slot + outer.width() as u32)
        }
        // The `Project` that puts the sides of a swapped join back in order, and the members of an inheritance tree
        // (`Result` if there is none), whose rows are all in the layout of their parent.
        NodeKind::Project(_) | NodeKind::Append(_) | NodeKind::Result(_) => node
            .vars
            .iter()
            .position(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == super::super::ROWID_ATTNUM))
            .and_then(|slot| u32::try_from(slot).ok()),
        _ => None,
    }
}

/// `call`, a function in FROM, with its arguments folded as PG's `eval_const_expressions` folds them. The call itself
/// is left alone: it returns the rows.
pub(in crate::planner) fn simplify_arguments(st: &mut PlannerState, mut call: BoundExpr) -> Result<BoundExpr> {
    let arguments: Vec<&mut BoundExpr> = match &mut call.kind {
        ExprKind::FuncCall(f) => f.args.iter_mut().collect(),
        ExprKind::JsonTable(t) => std::iter::once(&mut t.context).chain(t.passing.iter_mut().map(|(_, value)| value)).collect(),
        _ => Vec::new(),
    };
    for argument in arguments {
        *argument = crate::simplify::simplify_expr(st, argument.clone())?;
    }
    Ok(call)
}
