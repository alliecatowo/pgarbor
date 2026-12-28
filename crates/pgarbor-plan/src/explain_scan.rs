//! How EXPLAIN shows a sub-select in FROM. PostgreSQL either makes it part of the query around it
//! (`pull_up_subqueries`), or plans it on its own and reads it through a `SubqueryScan`, which it drops again if that
//! only hands the rows on (`trivial_subqueryscan`). We always have a projection there ([`SubqueryScan`]):
//! [`mark_shown`] decides whether it is shown. The columns of one that is not shown are called what the sub-select calls
//! their values ([`ScanTerms`]).
use std::collections::HashMap;

use pgarbor_common::{stack, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::explain::drops_junk;
use crate::plan::{DistinctStrategy, NodeKind, PlanNode, ProjectNode, ShownProject, SubqueryScan};

/// By query level and range entry: the columns of a sub-select whose scan is not shown, by `attnum - 1`.
pub(crate) type ScanTerms = HashMap<(u32, u32), Vec<Option<Term>>>;

/// The value of a sub-select's column, as the sub-select writes it.
#[derive(Clone, Debug)]
pub(crate) struct Term {
    pub bare: String,
    pub qualified: String,
    /// A plain column, or in parentheses already.
    pub simple: bool,
    /// Its sub-select is part of the query around it, so a node there may be the one that computes it.
    pub merged: bool,
}

/// The query level whose range table names the columns in the terms of `node`: its `vars` and, unless it is the scan of a
/// sub-select, its expressions. Those of a set operation are the terms of its first arm.
pub(crate) fn terms_level(node: &PlanNode) -> u32 {
    let input = match &node.kind {
        NodeKind::Project(p) if p.scan.is_some() => None,
        NodeKind::BitmapHeapScan(_) | NodeKind::ModifyTable(_) => None,
        _ => node.children().into_iter().next(),
    };
    input.map_or(node.vars_level(), terms_level)
}

/// Decide which projections under `node` are shown. `filtered`: a condition above `node` is shown on the next node, and
/// `output` what is evaluated there, if that is not what the node itself returns. `names` are the range tables by level.
/// `returned`: how many of the node's columns its query returns, if the others are resjunk and only nodes that pass rows
/// on as they are stand between.
pub(crate) fn mark_shown(
    names: &[Vec<(String, Vec<String>)>],
    node: &mut PlanNode,
    filtered: bool,
    output: Option<Vec<BoundExpr>>,
    returned: Option<usize>,
) -> Result<()> {
    stack::check()?;
    let passes_on = drops_junk(node);
    match &mut node.kind {
        NodeKind::Filter(f) => mark_shown(names, &mut f.input, true, output, returned),
        NodeKind::BindCtes(b) => mark_shown(names, &mut b.input, filtered, output, returned),
        NodeKind::Project(p) if passes_on => {
            let returned = Some(p.exprs.len());
            mark_shown(names, &mut p.input, filtered, output, returned)
        }
        NodeKind::Sort(s) => mark_shown(names, &mut s.input, false, None, returned),
        NodeKind::Limit(l) => mark_shown(names, &mut l.input, false, None, returned),
        NodeKind::Distinct(d) => mark_shown(names, &mut d.input, false, None, returned),
        NodeKind::Project(p) => {
            let ProjectNode { input, exprs, scan, shown, .. } = p.as_mut();
            // A projection that hands every column on passes the resjunk ones on too.
            let same = |(at, e): (usize, &BoundExpr)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == at);
            let through = returned.filter(|_| scan.is_none() && exprs.len() == input.width() && exprs.iter().enumerate().all(same));
            let below = match scan {
                Some(scan) if scan.merged && !scan.copied => {
                    let value = |e: BoundExpr| match node.vars.iter().position(|v| *v == e) {
                        Some(i) => exprs.get(i).cloned().unwrap_or(e),
                        None => e,
                    };
                    let output = output.map(|list| list.into_iter().map(value).collect());
                    Some(output.unwrap_or_else(|| exprs.clone()))
                }
                Some(scan) => {
                    // PG `trivial_subqueryscan`: a column that is resjunk here and not in the sub-select keeps the scan.
                    let junk = returned.is_some_and(|n| n < scan.width);
                    let other = junk || !hands_on(scan, output.as_deref().unwrap_or(&node.vars), output.is_none());
                    // The rows a rule's action reads are a sub-query of the rewriter here only. PG puts OLD and NEW
                    // into the action's own query, so without a condition on them there is no scan to name.
                    // Keep Subquery Scan above a gated Result (One-Time Filter, e.g. bug #17972),
                    // a LockRows that carries extra row-mark columns, or a non-merged lateral
                    // subquery whose plan outputs or filters reference an outer query level
                    // (PG `trivial_subqueryscan`).
                    let gated_result = !scan.merged && has_gated_result(input);
                    let lock_rows = !scan.merged && has_lock_rows(input, exprs.len());
                    let outer_lateral = !scan.merged && has_outer_lateral(input, exprs.len());
                    let rewritten = alias(names, scan) == pgarbor_sql::ir::RULE_ROWS_ALIAS;
                    if filtered || scan.copied || (other || gated_result || lock_rows || outer_lateral) && !rewritten {
                        *shown = Some(ShownProject::Subquery { alias: alias(names, scan) });
                    }
                    None
                }
                None if computes(input, exprs) && !projects(input) => {
                    *shown = Some(ShownProject::Result);
                    None
                }
                None => Some(output.unwrap_or_else(|| exprs.iter().map(|e| over_input(e, input)).collect())),
            };
            mark_shown(names, input, filtered && shown.is_none(), below, through)
        }
        _ => {
            for child in node.children_mut() {
                mark_shown(names, child, false, None, None)?;
            }
            Ok(())
        }
    }
}

fn has_gated_result(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Filter(f) if f.gate => return true,
            NodeKind::Result(r) => return r.one_time_filter.as_ref().is_some_and(|e| !e.is_false_const()),
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            _ => return false,
        }
    }
}

fn has_lock_rows(node: &PlanNode, outer_width: usize) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::LockRows(l) => return l.input.width() > outer_width,
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            _ => return false,
        }
    }
}

fn has_outer_lateral(node: &PlanNode, outer_width: usize) -> bool {
    let is_outer = |e: &BoundExpr| {
        e.any(&mut |x| match &x.kind {
            ExprKind::OuterRef(_) => true,
            ExprKind::Column(c) => c.levels_up > 0,
            _ => false,
        })
    };
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Filter(f) => {
                if is_outer(&f.predicate) {
                    return true;
                }
                cur = &f.input;
            }
            NodeKind::Limit(l) => {
                // PG `trivial_subqueryscan` (setrefs.c:1494): keep Subquery Scan when the parent
                // drops all columns (e.g. EXISTS) while the child Limit retains outer-param outputs;
                // do not trigger on an internal ORDER BY distance column in non-empty lateral scans.
                if outer_width == 0 && !cur.vars.is_empty() && cur.vars.iter().any(is_outer) {
                    return true;
                }
                cur = &l.input;
            }
            _ => return false,
        }
    }
}

fn alias(names: &[Vec<(String, Vec<String>)>], scan: &SubqueryScan) -> String {
    let entry = usize::try_from(scan.rt_index).ok().and_then(|rt| rt.checked_sub(1));
    entry.and_then(|at| names.get(scan.level as usize)?.get(at)).map(|(alias, _)| alias.clone()).unwrap_or_default()
}

/// Whether `output` is all columns of the sub-select's plan in their order (PG `trivial_subqueryscan`).
fn hands_on(scan: &SubqueryScan, output: &[BoundExpr], own: bool) -> bool {
    let is_column = |(e, attnum): (&BoundExpr, usize)| match &e.kind {
        ExprKind::Column(c) => c.levels_up == 0 && c.rt_index == scan.rt_index && usize::try_from(c.attnum) == Ok(attnum),
        _ => false,
    };
    (own && scan.whole) || (output.len() == scan.width && output.iter().zip(1..).all(is_column))
}

/// Whether the query of `plan` groups or windows by a value it does not return. PostgreSQL carries such a key as a
/// resjunk column of the sub-select, so that the scan of it hands on fewer columns than it reads.
pub(crate) fn keys_left_out(plan: &PlanNode) -> bool {
    let mut node = plan;
    loop {
        let left_out = |key: &BoundExpr, input: &PlanNode| {
            let term = over_input(key, input);
            !matches!(term.kind, ExprKind::Const(_)) && !plan.vars.contains(&term)
        };
        match &node.kind {
            NodeKind::Aggregate(a) if a.group_keys.iter().any(|k| left_out(k, &a.input)) => return true,
            NodeKind::WindowAgg(w) => {
                let keys = w.partition_by.iter().chain(w.order_by.iter().map(|k| &k.expr));
                if keys.into_iter().any(|k| left_out(k, &w.input)) {
                    return true;
                }
            }
            // The columns of a sub-select below are its own.
            NodeKind::Project(p) if p.scan.is_some() => return false,
            _ => {}
        }
        match node.children()[..] {
            [child] => node = child,
            _ => return false,
        }
    }
}

/// `e` as it reads where it refers to a slot of `input`.
pub(crate) fn over_input(e: &BoundExpr, input: &PlanNode) -> BoundExpr {
    over_row(e, &input.vars)
}

/// `e` with the slots it reads by position written as the terms `row` has there.
pub(crate) fn over_row(e: &BoundExpr, row: &[BoundExpr]) -> BoundExpr {
    if !e.any(&mut |x| matches!(x.kind, ExprKind::InputRef(_))) {
        return e.clone();
    }
    let named = e.clone().transform(&mut |x: BoundExpr| {
        Ok(match &x.kind {
            ExprKind::InputRef(i) => row.get(*i as usize).cloned().unwrap_or(x),
            _ => x,
        })
    });
    named.unwrap_or_else(|_| e.clone())
}

/// Whether one of `exprs` is no value that `input` returns.
fn computes(input: &PlanNode, exprs: &[BoundExpr]) -> bool {
    let given = |e: &BoundExpr| matches!(e.kind, ExprKind::InputRef(_) | ExprKind::Column(_) | ExprKind::Const(_)) || input.vars.contains(e);
    !exprs.iter().all(given)
}

/// Whether the node that `input` is shown as evaluates expressions (PG `is_projection_capable_plan`).
fn projects(input: &PlanNode) -> bool {
    match &input.kind {
        NodeKind::ProjectSet(_) | NodeKind::Sort(_) | NodeKind::Limit(_) | NodeKind::Materialize(_) | NodeKind::SetOp(_) => false,
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Hashed),
        // The rows of a union in FROM.
        NodeKind::Project(p) if p.scan.as_ref().is_some_and(|scan| scan.merged) => !matches!(p.input.kind, NodeKind::Append(_)),
        _ => true,
    }
}

/// Whether `node` returns the values of its input as they are, so that it computes none.
pub(crate) fn only_reads(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_)
        | NodeKind::LockRows(_)
        | NodeKind::Append(_)
        | NodeKind::SetOp(_) => true,
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Sorted),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{AppendNode, FilterNode, ResultNode};
    use pgarbor_types::TypeId;

    #[test]
    fn mark_shown_keeps_subquery_scan_over_gated_filter() {
        let names = vec![vec![("v1".to_string(), vec!["a".to_string()])]];
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let dummy_leaf = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
        let gate = PlanNode::new(
            NodeKind::Filter(Box::new(FilterNode {
                input: dummy_leaf,
                predicate: BoundExpr::bool_const(true),
                gate: true,
            })),
            Vec::new(),
        );
        let mut proj = ProjectNode::new(gate, vec![BoundExpr::new(ExprKind::InputRef(0), TypeId::INT4)]);
        proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
        let mut node = PlanNode::new(NodeKind::Project(Box::new(proj)), Vec::new());
        node.vars = vec![col];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, Some(ShownProject::Subquery { alias: "v1".to_string() }));
    }

    #[test]
    fn mark_shown_drops_subquery_scan_over_false_dummy_result() {
        let names = vec![vec![("v1".to_string(), vec!["a".to_string()])]];
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let dummy = PlanNode::new(
            NodeKind::Result(ResultNode {
                exprs: vec![col.clone()],
                one_time_filter: Some(BoundExpr::bool_const(false)),
                unscanned: Vec::new(),
            }),
            Vec::new(),
        );
        let mut proj = ProjectNode::new(dummy, vec![BoundExpr::new(ExprKind::InputRef(0), TypeId::INT4)]);
        proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
        let mut node = PlanNode::new(NodeKind::Project(Box::new(proj)), Vec::new());
        node.vars = vec![col];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, None);
    }

    #[test]
    fn mark_shown_keeps_subquery_scan_over_lock_rows_with_extra_ctid() {
        use crate::plan::{LockRowsNode, OutCol};
        let names = vec![vec![("ss".to_string(), vec!["f1".to_string()])]];
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let ctid = BoundExpr::column(0, 1, -1, TypeId::TID);
        let mut leaf = PlanNode::new(
            NodeKind::Append(AppendNode::default()),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        leaf.vars = vec![col.clone(), ctid.clone()];
        let mut lock = PlanNode::new(
            NodeKind::LockRows(Box::new(LockRowsNode { input: leaf, targets: Vec::new() })),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        lock.vars = vec![col.clone(), ctid];
        let mut proj = ProjectNode::new(lock, vec![BoundExpr::new(ExprKind::InputRef(0), TypeId::INT4)]);
        proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
        let mut node = PlanNode::new(NodeKind::Project(Box::new(proj)), vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }]);
        node.vars = vec![col];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, Some(ShownProject::Subquery { alias: "ss".to_string() }));
    }

    #[test]
    fn mark_shown_does_not_insert_result_over_append() {
        use crate::plan::OutCol;
        let names = vec![vec![("t".to_string(), vec!["id".to_string()])]];
        let id = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let one_minus_id = BoundExpr::new(
            ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr {
                op: pgarbor_sql::ir::OpRef { op: 513, proc: 181, name: "-".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 },
                args: vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4), id.clone()],
            })),
            TypeId::INT4,
        );
        let mut append = PlanNode::new(NodeKind::Append(AppendNode::default()), vec![OutCol { name: "id".into(), ty: TypeId::INT4 }]);
        append.vars = vec![id];
        let mut node = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(append, vec![one_minus_id.clone()]))), vec![OutCol { name: "min".into(), ty: TypeId::INT4 }]);
        node.vars = vec![one_minus_id];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, None);
    }

    #[test]
    fn mark_shown_keeps_non_merged_subquery_scan_with_outer_lateral_ref() {
        use crate::plan::OutCol;
        let names = vec![vec![("t2".to_string(), vec!["x".to_string(), "two".to_string()])]];
        let outer_col = BoundExpr::column(1, 1, 1, TypeId::INT4);
        let own_col = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let mut leaf = PlanNode::new(
            NodeKind::Append(AppendNode::default()),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }, OutCol { name: "two".into(), ty: TypeId::INT4 }],
        );
        leaf.vars = vec![outer_col.clone(), own_col.clone()];
        let mut filtered = PlanNode::new(
            NodeKind::Filter(Box::new(FilterNode { input: leaf, predicate: outer_col.clone(), gate: false })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }, OutCol { name: "two".into(), ty: TypeId::INT4 }],
        );
        filtered.vars = vec![outer_col.clone(), own_col.clone()];
        let mut proj = ProjectNode::new(filtered, vec![BoundExpr::input_ref(0, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)]);
        proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 2, merged: false, whole: true, copied: false }));
        let mut node = PlanNode::new(
            NodeKind::Project(Box::new(proj)),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }, OutCol { name: "two".into(), ty: TypeId::INT4 }],
        );
        node.vars = vec![outer_col, own_col];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, Some(ShownProject::Subquery { alias: "t2".to_string() }));
    }

    #[test]
    fn mark_shown_drops_subquery_scan_over_seq_scan_with_outer_filter() {
        use crate::plan::{OutCol, SeqScan, TableRef};
        let names = vec![vec![("s".to_string(), vec!["q1".to_string()])]];
        let outer_col = BoundExpr::column(1, 2, 1, TypeId::INT8);
        let own_col = BoundExpr::column(0, 1, 1, TypeId::INT8);
        let table = TableRef {
            oid: 16384,
            schema: "public".into(),
            name: "int8_tbl".into(),
            alias: "t3".into(),
            ncols: 1,
            col_types: vec![TypeId::INT8],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let mut scan = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table,
                filter: Some(outer_col),
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            vec![OutCol { name: "q1".into(), ty: TypeId::INT8 }],
        );
        scan.vars = vec![own_col.clone()];
        let mut proj = ProjectNode::new(scan, vec![BoundExpr::input_ref(0, TypeId::INT8)]);
        proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
        let mut node = PlanNode::new(
            NodeKind::Project(Box::new(proj)),
            vec![OutCol { name: "q1".into(), ty: TypeId::INT8 }],
        );
        node.vars = vec![own_col];
        mark_shown(&names, &mut node, false, None, None).expect("mark_shown");
        let NodeKind::Project(p) = &node.kind else { unreachable!() };
        assert_eq!(p.shown, None);
    }
}
