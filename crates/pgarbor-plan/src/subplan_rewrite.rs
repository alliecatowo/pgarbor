//! Correlation variable rewriting and generic expression walks over `PlanNode` trees.
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, OuterRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::compare::{is_hashable, is_orderable};
use pgarbor_types::{oids, TypeId};

use crate::context::PlannerState;
use crate::plan::{ConflictPlanAction, KeyEq, NodeKind, PlanNode};

/// Whether a hash table of values of type `column` answers for a test value of type `test`.
pub(crate) fn hashes(env: &pgarbor_catalog::CatalogEnv, test: TypeId, column: TypeId) -> Result<bool> {
    // A hashed set compares key bytes; records are compared by their `=` operator, row by row.
    Ok(test.oid == column.oid && test.oid != oids::RECORD && is_orderable(env, test)? && is_hashable(env, test)?)
}

// ---------------------------------------------------------------------------------------------
// Correlation
// ---------------------------------------------------------------------------------------------

/// Result of rewriting the references of one sub-plan body.
pub(crate) struct Correlation {
    /// `(levels_up, rt_index, attnum)` of each parameter as the body's own level writes it.
    keys: Vec<(u32, u32, i16)>,
    /// Parameter values, in the owning level's terms (`Column{levels_up: k - 1}` for `Column{levels_up: k}`).
    pub(crate) args: Vec<BoundExpr>,
    /// Worst volatility of the body's expressions.
    pub(crate) volatility: Volatility,
}

impl Default for Correlation {
    fn default() -> Self {
        Correlation { keys: Vec::new(), args: Vec::new(), volatility: Volatility::Immutable }
    }
}

/// Rewrite every outer `Column` of the sub-plan tree `root` into a parameter (module docs, step 2).
/// The trees of a body that has two share `corr`.
pub(crate) fn correlate_body(st: &PlannerState, root: &mut PlanNode, corr: &mut Correlation) -> Result<()> {
    let root_level = root.level;
    // Levels of derived tables and WITH queries inside the sub-query itself are not outer levels.
    correlate_tree(root, &|level, levels_up| st.levels_out(level, root_level, levels_up), corr)
}

/// [`correlate_body`]; `out` tells how many levels out of the root's a column of a node's level is (0: not outside).
pub(super) fn correlate_tree(root: &mut PlanNode, out: &dyn Fn(u32, u32) -> u32, corr: &mut Correlation) -> Result<()> {
    let Correlation { keys, args, volatility } = corr;
    visit_node_exprs_mut(root, 0, &mut |x: &mut BoundExpr, level: u32, loops: u32| -> Result<()> {
        let taken = std::mem::replace(x, BoundExpr::bool_const(false));
        let rewritten = taken.transform(&mut |n: BoundExpr| -> Result<BoundExpr> { correlate_column(n, &|levels_up| out(level, levels_up), loops, keys, args) })?;
        let v = rewritten.volatility();
        if v > *volatility {
            *volatility = v;
        }
        *x = rewritten;
        Ok(())
    })
}

/// Replace one reference to a column outside the sub-query by a parameter reference (other expressions
/// are returned as is). `out` maps its `levels_up` to the levels out of the sub-query's own, and the expression sits
/// on the inner side of `loops` nested loops, each of which puts its own parameters before the sub-plan's.
fn correlate_column(
    n: BoundExpr,
    out: &dyn Fn(u32) -> u32,
    loops: u32,
    keys: &mut Vec<(u32, u32, i16)>,
    args: &mut Vec<BoundExpr>,
) -> Result<BoundExpr> {
    let col = match &n.kind {
        ExprKind::Column(c) => Some((*c, out(c.levels_up))),
        _ => None,
    };
    let (c, levels) = match col {
        Some((c, levels)) if levels > 0 => (c, levels),
        _ => return Ok(n),
    };
    let key = (levels, c.rt_index, c.attnum);
    let index = match keys.iter().position(|k| *k == key) {
        Some(i) => i,
        None => {
            keys.push(key);
            args.push(BoundExpr::column(key.0 - 1, c.rt_index, c.attnum, n.ty));
            keys.len() - 1
        }
    };
    let ty = n.ty;
    Ok(BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: loops, index: index as u32 }), ty))
}

// ---------------------------------------------------------------------------------------------
// Generic walk over every expression of a plan tree (node-owned expressions only; sub-plan bodies
// stored in `Plan::subplans` are separate trees and are not visited).
// ---------------------------------------------------------------------------------------------

/// Apply `f` to every expression stored in `node` (and its descendants): node fields, planner scratch
/// `vars` and `ordering`. `f` also gets the query level of the node and the number of nested loops whose
/// inner side holds it (`loops` for `node` itself).
fn visit_node_exprs_mut(
    node: &mut PlanNode,
    loops: u32,
    f: &mut dyn FnMut(&mut BoundExpr, u32, u32) -> Result<()>,
) -> Result<()> {
    let level = node.level;
    let own = &mut |e: &mut BoundExpr| f(e, level, loops);
    visit_kind_exprs_mut(&mut node.kind, own)?;
    visit_vec(&mut node.vars, own)?;
    for k in node.ordering.iter_mut() {
        own(&mut k.expr)?;
    }
    for (child, loops) in node.children_mut_in_loops(loops) {
        visit_node_exprs_mut(child, loops, f)?;
    }
    Ok(())
}

pub(super) fn visit_vec(v: &mut [BoundExpr], f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    for e in v.iter_mut() {
        f(e)?;
    }
    Ok(())
}

fn visit_opt(e: &mut Option<BoundExpr>, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    if let Some(x) = e {
        f(x)?;
    }
    Ok(())
}

fn visit_sort_keys(keys: &mut [crate::plan::SortKeySpec], f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    for k in keys.iter_mut() {
        f(&mut k.expr)?;
    }
    Ok(())
}

fn visit_frame_bound(b: &mut FrameBound, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => f(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => Ok(()),
    }
}

/// The expressions of one node kind (exhaustive over `NodeKind`; children are visited by the caller).
pub(super) fn visit_kind_exprs_mut(kind: &mut NodeKind, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    match kind {
        NodeKind::Gather(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr)?;
            }
        }
        NodeKind::Result(n) => {
            visit_vec(&mut n.exprs, f)?;
            visit_opt(&mut n.one_time_filter, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    f(v)?;
                }
                visit_vec(&mut tid.conds, f)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => f(e)?,
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &mut n.bounds.lower {
                f(&mut r.value)?;
            }
            if let Some(r) = &mut n.bounds.upper {
                f(&mut r.value)?;
            }
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    f(value)?;
                }
                visit_vec(&mut m.order_by, f)?;
            }
            visit_vec(&mut n.index_cond, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            visit_vec(&mut n.recheck, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                f(value)?;
            }
            visit_vec(&mut n.index_cond, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => visit_opt(&mut n.filter, f)?,
        NodeKind::VirtualScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e)?;
            }
            for (_, e) in n.eq_filters.iter_mut() {
                f(e)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in n.rows.iter_mut() {
                    visit_vec(row, f)?;
                }
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for item in n.funcs.iter_mut() {
                f(&mut item.expr)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::CteScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::WorkTableScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::TransitionScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::Filter(n) => {
            f(&mut n.predicate)?;
        }
        NodeKind::Project(n) => {
            visit_vec(&mut n.exprs, f)?;
        }
        NodeKind::BindCtes(n) => {
            for bind in &mut n.binds {
                visit_vec(&mut bind.params, f)?;
            }
        }
        NodeKind::ProjectSet(n) => {
            visit_vec(&mut n.exprs, f)?;
        }
        NodeKind::NestedLoop(n) => {
            visit_opt(&mut n.qual, f)?;
            visit_vec(&mut n.inner_params, f)?;
        }
        NodeKind::HashJoin(n) => {
            visit_vec(&mut n.outer_keys, f)?;
            visit_vec(&mut n.inner_keys, f)?;
            visit_opt(&mut n.qual, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                f(&mut k.expr)?;
            }
            for k in n.right_keys.iter_mut() {
                f(&mut k.expr)?;
            }
            visit_opt(&mut n.qual, f)?;
        }
        NodeKind::Aggregate(n) => {
            visit_vec(&mut n.group_keys, f)?;
            for agg in n.aggs.iter_mut() {
                visit_vec(&mut agg.args, f)?;
                visit_vec(&mut agg.direct_args, f)?;
                visit_opt(&mut agg.filter, f)?;
                visit_sort_keys(&mut agg.order_by, f)?;
            }
            visit_opt(&mut n.having, f)?;
        }
        NodeKind::WindowAgg(n) => {
            visit_vec(&mut n.partition_by, f)?;
            visit_sort_keys(&mut n.order_by, f)?;
            visit_frame_bound(&mut n.frame.start, f)?;
            visit_frame_bound(&mut n.frame.end, f)?;
            for call in n.funcs.iter_mut() {
                visit_vec(&mut call.args, f)?;
                visit_opt(&mut call.filter, f)?;
            }
            visit_opt(&mut n.run_condition, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::Sort(n) => {
            visit_sort_keys(&mut n.keys, f)?;
        }
        NodeKind::Limit(n) => {
            visit_opt(&mut n.count, f)?;
            visit_opt(&mut n.offset, f)?;
            visit_sort_keys(&mut n.ties_keys, f)?;
        }
        NodeKind::ModifyTable(n) => {
            for (_, _, e) in n.target.checks.iter_mut() {
                f(e)?;
            }
            for w in n.target.wco.iter_mut() {
                f(&mut w.expr)?;
            }
            if let Some(ins) = &mut n.insert {
                for (_, e) in ins.defaults.iter_mut() {
                    f(e)?;
                }
                for (_, e) in ins.generated.iter_mut() {
                    f(e)?;
                }
                if let Some(conflict) = &mut ins.on_conflict
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &mut conflict.action {
                        for (_, e) in assignments.iter_mut() {
                            f(e)?;
                        }
                        visit_opt(where_, f)?;
                    }
            }
            if let Some(upd) = &mut n.update {
                for (_, e) in upd.assignments.iter_mut() {
                    f(e)?;
                }
                for (_, e) in upd.generated.iter_mut() {
                    f(e)?;
                }
            }
            if let Some(mg) = &mut n.merge {
                for a in mg.actions.iter_mut() {
                    visit_opt(&mut a.condition, f)?;
                    match &mut a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter_mut().chain(u.generated.iter_mut()) {
                                f(e)?;
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            visit_vec(values, f)?;
                            for (_, e) in spec.defaults.iter_mut().chain(spec.generated.iter_mut()) {
                                f(e)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            visit_vec(&mut n.returning, f)?;
        }
        NodeKind::Memoize(n) => visit_vec(&mut n.keys, f)?,
        // Nodes whose only children are plan nodes (no expressions of their own).
        NodeKind::Append(n) => {
            visit_sort_keys(&mut n.merge, f)?;
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| f(e))?;
            }
        }
        NodeKind::Distinct(_) | NodeKind::SetOp(_) | NodeKind::Materialize(_) | NodeKind::LockRows(_) => {}
    }
    Ok(())
}
