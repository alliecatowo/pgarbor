//! The rows of several inputs as one: the members of an inheritance tree and the inputs of `UNION ALL` (PG "append relations",
//! `add_paths_to_append_rel`).
//!
//! The inputs are read one after the other (`Append`), or merged when the rows are wanted in an order that some input has
//! (`Merge Append`, for which the other inputs are sorted). An input that is such a node itself gives its own inputs
//! ([`Path::parts`]), so that there is one node for a tree of them (PG `accumulate_append_subpath`).
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::cost::{CPU_OPERATOR_COST, CPU_TUPLE_COST};
use crate::logical::{LogicalNode, LogicalPlan, LogicalSetKind, ScanSource};
use crate::partprune::PruneTree;
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AppendNode, NodeKind, OutCol, SortKeySpec};
use crate::scan_cost::Cost;

/// The node over the inputs.
#[derive(Debug, Default)]
pub(crate) struct Shape {
    pub vars: Vec<BoundExpr>,
    pub out: Vec<OutCol>,
    /// Range entries that the rows stand for ([`AppendNode::rels`]).
    pub rels: Vec<u32>,
    pub prune: Option<Box<PruneTree>>,
}

/// An input and the order wanted of all rows, in the terms of the columns of the input: as many keys as it can be sorted by.
pub(crate) struct Input {
    pub rel: Rel,
    pub keys: Vec<SortKeySpec>,
}

/// Whether the scan `lp` stands for the rows of several inputs.
pub(crate) fn is_append_rel(st: &PlannerState, lp: &LogicalPlan) -> bool {
    let LogicalNode::Scan(scan) = &lp.node else { return false };
    match &scan.source {
        ScanSource::Table { is_virtual: false, .. } => st.is_inherit_scan(lp.level, scan.rt_index),
        ScanSource::Subquery(child) => is_union_all(child),
        _ => false,
    }
}

pub(crate) fn is_union_all(lp: &LogicalPlan) -> bool {
    matches!(&lp.node, LogicalNode::SetOp(s) if s.kind == LogicalSetKind::UnionAll)
}

/// Whether `lp` has no rows, because of a condition that is false whatever they are (PG `is_dummy_rel`).
pub(crate) fn is_empty(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Project(p) => is_empty(&p.input),
        LogicalNode::Sort(s) => is_empty(&s.input),
        LogicalNode::Distinct(d) => is_empty(&d.input),
        LogicalNode::Filter(f) => crate::planner::is_const_false(&f.quals) || is_empty(&f.input),
        LogicalNode::Scan(s) => crate::planner::is_const_false(&s.quals),
        _ => false,
    }
}

/// The ways to get the rows of all `inputs`, which are wanted for `goal`.
pub(crate) fn paths(st: &PlannerState, inputs: &[Input], goal: &Goal, shape: Shape) -> Result<Rel> {
    let shape = Rc::new(shape);
    let mut out = Rel::new(goal.first_rows(), Rc::default());
    let cheapest = inputs.iter().map(|i| i.rel.cheapest().cloned()).collect::<Result<_>>()?;
    out.add(append(st, cheapest, Vec::new(), &shape));
    if goal.first_rows() {
        let quickest = inputs.iter().map(|i| i.rel.quickest().cloned()).collect::<Result<_>>()?;
        out.add(append(st, quickest, Vec::new(), &shape));
    }
    // The orders that some input has.
    let common = inputs.iter().map(|i| i.keys.len()).min().unwrap_or(0).min(goal.order.len());
    let mut orders: Vec<Vec<SortKeySpec>> = Vec::new();
    for input in inputs {
        for path in &input.rel.paths {
            let keys = &input.keys[..common];
            let mut order = goal.order[..common].to_vec();
            order.truncate(input.rel.equal.leading(&path.order, keys));
            if goal.any_sequence {
                order = input.rel.equal.leading_in_any_sequence(&path.order, keys).into_iter().map(|i| goal.order[i].clone()).collect();
            }
            if !order.is_empty() && !orders.contains(&order) {
                orders.push(order);
            }
        }
    }
    for order in orders {
        let ways: &[bool] = if goal.first_rows() { &[false, true] } else { &[false] };
        // A limit bounds the sort of an input only when the merge has all of the wanted order: rows that tie on a part of
        // it are still to be told apart above (PG `create_merge_append_path`).
        let kept = goal.kept.filter(|_| !goal.any_sequence && order == goal.order);
        for by_startup in ways {
            let mut sorted = Vec::with_capacity(inputs.len());
            for Input { rel, keys } in inputs {
                let own = order.iter().filter_map(|o| goal.order.iter().position(|k| k == o).and_then(|i| keys.get(i)).cloned());
                let own = rel.equal.needed(&own.collect::<Vec<_>>());
                sorted.push(match rel.sorted(&own, *by_startup) {
                    Some(path) => Rc::clone(path),
                    None => Rc::new(crate::paths::sort(st, rel.cheapest()?, own, 0, 1.0, kept)),
                });
            }
            out.add(append(st, sorted, order.clone(), &shape));
        }
    }
    Ok(out)
}

/// All rows of `inputs` (PG `create_append_path`), merged by `keys` if there are any (PG `create_merge_append_path`), by
/// which each input is sorted already.
pub(crate) fn append(st: &PlannerState, inputs: Vec<Rc<Path>>, keys: Vec<SortKeySpec>, shape: &Rc<Shape>) -> Path {
    let (cost, rows) = append_cost(&inputs, !keys.is_empty());
    let mut parts: Vec<Rc<Path>> = Vec::with_capacity(inputs.len());
    for input in &inputs {
        let flat = if input.parts.is_empty() { std::slice::from_ref(input) } else { &input.parts };
        parts.extend(flat.iter().cloned());
    }
    if let ([_], [only]) = (inputs.as_slice(), parts.as_slice()) {
        return Path { order: keys, parts: Vec::new(), ..renamed(st, only, &shape) };
    }
    let width = inputs.iter().map(|p| p.width).fold(0.0, f64::max);
    let disabled = inputs.iter().map(|p| p.disabled).sum();
    let order = keys.clone();
    // The keys are found in the row by their expressions.
    let named = |k: SortKeySpec| match shape.vars.iter().find(|v| k.orders(v)) {
        Some(v) => SortKeySpec { expr: v.clone(), ..k },
        None => k,
    };
    let keys: Vec<SortKeySpec> = keys.into_iter().map(named).collect();
    // The steps of run-time pruning count the inputs of this node, so it stays one.
    let given = if shape.prune.is_none() { parts.clone() } else { Vec::new() };
    let shape = Rc::clone(shape);
    let path = Path::new(st, cost, rows, width, move |st| {
        let mut children = Vec::with_capacity(parts.len());
        for part in &parts {
            children.push(part.build(st)?);
        }
        if let Some((first, others)) = children.split_first() {
            others.iter().try_for_each(|child| crate::setop::check_same_row_shape(first, child))?;
        }
        let kind = AppendNode { children, merge: keys.clone(), rels: shape.rels.clone(), prune: shape.prune.clone(), ..AppendNode::default() };
        let mut node = st.new_node(NodeKind::Append(kind), shape.out.clone());
        node.vars.clone_from(&shape.vars);
        Ok(node)
    });
    Path { order, disabled, parts: given, ..path }
}

/// The only input that is left, `part`, with its columns under the names of the `Append`.
fn renamed(st: &PlannerState, part: &Path, shape: &Rc<Shape>) -> Path {
    let shape = Rc::clone(shape);
    let path = part.above(st, part.cost, move |st, mut node| {
        if node.width() != shape.vars.len() {
            return Err(PgError::internal("an input of an Append with another number of columns"));
        }
        // An expression of an input that is gone names tables that are not in the plan. It needs a step that carries it.
        let simple = shape.vars.iter().all(|v| matches!(v.kind, ExprKind::Column(_) | ExprKind::Const(_)));
        if node.vars != shape.vars && !(simple && matches!(node.kind, NodeKind::Project(_))) {
            let kind = AppendNode { children: vec![node], rels: shape.rels.clone(), ..AppendNode::default() };
            node = st.new_node(NodeKind::Append(kind), shape.out.clone());
        }
        node.vars.clone_from(&shape.vars);
        Ok(node)
    });
    Path { level: part.level, order: Vec::new(), ..path }
}

/// PG `cost_append`, `cost_merge_append`.
pub(crate) fn append_cost(inputs: &[Rc<Path>], merges: bool) -> (Cost, f64) {
    // What an `Append` does with a row, as a part of `cpu_tuple_cost`.
    const SHARE: f64 = 0.5;
    let rows: f64 = inputs.iter().map(|p| p.rows).sum();
    let total: f64 = inputs.iter().map(|p| p.cost.total).sum::<f64>() + CPU_TUPLE_COST * SHARE * rows;
    if !merges {
        return (Cost { startup: inputs.first().map_or(0.0, |p| p.cost.startup), total }, rows);
    }
    let streams = (inputs.len() as f64).max(2.0);
    let compare = 2.0 * CPU_OPERATOR_COST * streams.log2();
    let startup = inputs.iter().map(|p| p.cost.startup).sum::<f64>() + compare * streams;
    (Cost { startup, total: total + compare * streams + compare * rows }, rows)
}
