//! Ported from PostgreSQL's `src/backend/optimizer/prep/prepunion.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Portions Copyright (c) 1996-2025, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! Routines to plan set-operation queries (UNION / UNION ALL / INTERSECT / EXCEPT / recursive UNION).
//!
//! There are two code paths in the planner for set-operation queries.
//! If a subquery consists entirely of simple UNION ALL operations, it is converted into an "append relation"
//! (see `pull_up.rs` / `prepjointree.rs` and `append.rs`). Otherwise, it is handled by the general code in
//! this module (`plan_set_operations` and its subroutines).
//!
//! Note: this module is structured for direct wiring via `pub(crate) mod prepunion;` in `optimizer/mod.rs`
//! (and `upper.rs` / `planner.rs` once the upper-planner port lands).

#[path = "prepunion_ops.rs"]
mod ops;
#[path = "prepunion_paths.rs"]
mod paths;
#[cfg(test)]
#[path = "prepunion_tests.rs"]
mod tests;

use paths::{generate_recursion_path, recurse_set_operations};


use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind};
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::compare::is_hashable;
use pgarbor_types::oids;
use pgarbor_types::TypeId;

use super::relids::Relids;
use crate::context::PlannerState;
use crate::plan::SetOpCmd;
use crate::scan_cost::Cost;

/// `APPEND_CPU_COST_MULTIPLIER` (from `costsize.c`).
const APPEND_CPU_COST_MULTIPLIER: f64 = 0.5;
/// `STD_FUZZ_FACTOR` (from `pathnode.c`).
const STD_FUZZ_FACTOR: f64 = 1.01;

/// PostgreSQL `SetOperation` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetOpKind {
    Union,
    Intersect,
    Except,
}

/// PostgreSQL `SetOpStrategy` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetOpStrategy {
    Sorted,
    Hashed,
}

/// PostgreSQL `TargetEntry` subset needed by `prepunion.c`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetOpTargetEntry {
    pub expr: BoundExpr,
    pub resno: i16,
    pub resname: String,
    pub ressortgroupref: u32,
    pub resjunk: bool,
}

/// PostgreSQL `SortGroupClause` subset needed by `prepunion.c`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SortGroupClause {
    pub tle_sort_group_ref: u32,
    pub eqop: Oid,
    pub sortop: Oid,
    pub nulls_first: bool,
    pub hashable: bool,
}

/// PostgreSQL `SetOperationStmt` node (and leaf `RangeTblRef`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SetOpTree {
    /// Leaf `RangeTblRef` indexing `simple_subqueries` (1-based `rtindex`).
    Leaf(u32),
    /// Internal `SetOperationStmt`.
    Op(Box<SetOperationStmt>),
}

/// PostgreSQL `SetOperationStmt`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetOperationStmt {
    pub op: SetOpKind,
    pub all: bool,
    pub larg: SetOpTree,
    pub rarg: SetOpTree,
    pub col_types: Vec<TypeId>,
    pub col_collations: Vec<Oid>,
    pub group_clauses: Vec<SortGroupClause>,
}

/// Planner representation of a subquery leaf in a set-operation tree.
#[derive(Clone, Debug)]
pub(crate) struct SetOpSubquery {
    pub processed_tlist: Vec<SetOpTargetEntry>,
    pub parse_target_list: Vec<SetOpTargetEntry>,
    pub has_grouping_or_distinct: bool,
    pub consider_parallel: bool,
    pub has_lateral_refs: bool,
    pub limit_tuples: f64,
    pub setop_pathkeys: Vec<u32>,
    pub paths: Vec<SetOpPath>,
    pub partial_paths: Vec<SetOpPath>,
    pub cheapest_total_path: Option<SetOpPath>,
    pub estimated_groups: Option<f64>,
}

/// Kind of path produced inside `prepunion.rs`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SetOpPathKind {
    SubqueryScan {
        rtindex: u32,
        subpath: Box<SetOpPath>,
        trivial_tlist: bool,
    },
    Append {
        subpaths: Vec<SetOpPath>,
        first_partial_path: usize,
        parallel_aware: bool,
        parallel_workers: u32,
    },
    MergeAppend {
        subpaths: Vec<SetOpPath>,
        pathkeys: Vec<u32>,
    },
    Gather {
        subpath: Box<SetOpPath>,
        workers: u32,
    },
    Sort {
        subpath: Box<SetOpPath>,
        pathkeys: Vec<u32>,
        limit_tuples: f64,
    },
    IncrementalSort {
        subpath: Box<SetOpPath>,
        pathkeys: Vec<u32>,
        presorted_keys: usize,
        limit_tuples: f64,
    },
    UpperUnique {
        subpath: Box<SetOpPath>,
        num_cols: usize,
        num_groups: f64,
    },
    AggHashed {
        subpath: Box<SetOpPath>,
        group_list: Vec<SortGroupClause>,
        num_groups: f64,
    },
    SetOp {
        cmd: SetOpCmd,
        strategy: SetOpStrategy,
        lpath: Box<SetOpPath>,
        rpath: Box<SetOpPath>,
        group_list: Vec<SortGroupClause>,
        num_groups: f64,
        num_output_rows: f64,
    },
    RecursiveUnion {
        lpath: Box<SetOpPath>,
        rpath: Box<SetOpPath>,
        group_list: Vec<SortGroupClause>,
        wt_param_id: i32,
        num_groups: f64,
    },
    Projection {
        subpath: Box<SetOpPath>,
        tlist: Vec<SetOpTargetEntry>,
    },
    LeafPlaceholder {
        rtindex: u32,
    },
}

/// Path node for set-operation upper relations.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetOpPath {
    pub kind: SetOpPathKind,
    pub cost: Cost,
    pub rows: f64,
    pub width: f64,
    pub disabled_nodes: u32,
    pub pathkeys: Vec<u32>,
    pub parallel_safe: bool,
    pub parallel_workers: u32,
}

/// `RelOptInfo` analogue for set-operation subtrees and leaf subqueries.
#[derive(Clone, Debug)]
pub(crate) struct SetOpRel {
    pub is_subquery: bool,
    pub relids: Relids,
    pub rows: f64,
    pub consider_parallel: bool,
    pub consider_startup: bool,
    pub has_lateral_refs: bool,
    pub reltarget: Vec<SetOpTargetEntry>,
    pub pathlist: Vec<SetOpPath>,
    pub partial_pathlist: Vec<SetOpPath>,
    pub cheapest_total_path: Option<SetOpPath>,
    pub subroot: Option<SetOpSubquery>,
}

/// Per-query state passed through `plan_set_operations` and its subroutines.
type PlanLeafFn<'a> = dyn FnMut(u32, Option<&SetOperationStmt>, f64) -> Result<SetOpSubquery> + 'a;
type EstimateGroupsFn<'a> = dyn Fn(&SetOpSubquery, f64) -> f64 + 'a;

pub(crate) struct SetOpRoot<'a, 'b> {
    pub st: &'a PlannerState<'b>,
    pub topop: &'a SetOperationStmt,
    pub has_recursion: bool,
    pub wt_param_id: i32,
    pub tuple_fraction: f64,
    pub has_outer_plan_params: bool,
    pub query_pathkeys: Vec<u32>,
    pub non_recursive_path: Option<SetOpPath>,
    pub processed_tlist: Vec<SetOpTargetEntry>,
    /// Leaf subqueries indexed by 1-based `rtindex`.
    pub subqueries: Vec<Option<SetOpSubquery>>,
    /// Optional callback invoked when `recurse_set_operations` plans a leaf subquery.
    pub plan_leaf: Option<&'a mut PlanLeafFn<'a>>,
    /// Optional callback to insert a datatype coercion when `generate_setop_tlist` sees differing types.
    pub coerce_expr: Option<&'a dyn Fn(BoundExpr, TypeId) -> Result<BoundExpr>>,
    /// Optional callback for `estimate_num_groups` on a leaf subquery's `parse->targetList`.
    pub estimate_groups: Option<&'a EstimateGroupsFn<'a>>,
}

/// Result of `recurse_set_operations` / `plan_union_children`.
struct ChildResult {
    rel: SetOpRel,
    tlist: Vec<SetOpTargetEntry>,
    trivial_tlist: bool,
}

/// PG `pg_leftmost_one_pos32(n) + 1` worker count rule from `prepunion.c` (`generate_union_paths`) and
/// `allpaths.c` (`add_paths_to_append_rel`).
pub(crate) fn parallel_append_worker_count(
    max_child_workers: u32,
    num_children: usize,
    enable_parallel_append: bool,
    max_workers: u32,
) -> u32 {
    let mut parallel_workers = max_child_workers;
    if enable_parallel_append && num_children > 0 {
        let for_children = u32::BITS - (num_children as u32).leading_zeros();
        parallel_workers = parallel_workers.max(for_children).min(max_workers);
    }
    parallel_workers
}

/// PG `pg_leftmost_one_pos32(n) + 1` for `n > 0`.
pub(crate) fn parallel_append_workers(partial_pathlist: &[SetOpPath], enable_parallel_append: bool, max_workers: u32) -> u32 {
    let max_child = partial_pathlist.iter().map(|p| p.parallel_workers).max().unwrap_or(0);
    parallel_append_worker_count(max_child, partial_pathlist.len(), enable_parallel_append, max_workers)
}

/// PG `plan_union_children` flattening predicate: a child UNION may fold into its parent UNION only when
/// `all` is compatible (`child_all == parent_all || child_all`) and column type OIDs and collations match.
pub(crate) fn same_union_signature(
    child_all: bool,
    parent_all: bool,
    child_types: &[TypeId],
    parent_types: &[TypeId],
    child_collations: &[Oid],
    parent_collations: &[Oid],
) -> bool {
    (child_all == parent_all || child_all)
        && child_types.iter().map(|t| t.oid).eq(parent_types.iter().map(|t| t.oid))
        && child_collations == parent_collations
}

fn parallel_divisor(leader_participation: bool, parallel_workers: u32) -> f64 {
    let mut div = f64::from(parallel_workers);
    if leader_participation {
        let leader = 1.0 - 0.3 * f64::from(parallel_workers);
        if leader > 0.0 {
            div += leader;
        }
    }
    div
}

/// Add a path to `rel.pathlist`, keeping it sorted by `(disabled_nodes, cost.total, cost.startup)`
/// and pruning strictly dominated paths with matching pathkeys (PG `add_path`).
fn add_setop_path(rel: &mut SetOpRel, new_path: SetOpPath) {
    let mut i = 0;
    let mut insert_at = 0;
    while i < rel.pathlist.len() {
        let old = &rel.pathlist[i];
        let mut remove_old = false;
        let mut reject_new = false;
        let same_or_prefix = new_path.pathkeys.starts_with(&old.pathkeys) || old.pathkeys.starts_with(&new_path.pathkeys);
        if same_or_prefix && new_path.disabled_nodes == old.disabled_nodes {
            let new_longer = new_path.pathkeys.len() > old.pathkeys.len();
            let old_longer = old.pathkeys.len() > new_path.pathkeys.len();
            let new_better_total = old.cost.total > new_path.cost.total * STD_FUZZ_FACTOR;
            let old_better_total = new_path.cost.total > old.cost.total * STD_FUZZ_FACTOR;
            let startup_guard = |a: &SetOpPath, b: &SetOpPath| rel.consider_startup && b.cost.startup > a.cost.startup * STD_FUZZ_FACTOR;
            if new_better_total && !old_longer && !startup_guard(old, &new_path) && new_path.rows <= old.rows {
                remove_old = true;
            } else if old_better_total && !new_longer && !startup_guard(&new_path, old) && new_path.rows >= old.rows {
                reject_new = true;
            } else if !new_better_total && !old_better_total && new_longer && new_path.cost.startup <= old.cost.startup * STD_FUZZ_FACTOR && new_path.rows <= old.rows {
                remove_old = true;
            } else if !new_better_total && !old_better_total && old_longer && old.cost.startup <= new_path.cost.startup * STD_FUZZ_FACTOR && new_path.rows >= old.rows {
                reject_new = true;
            }
        } else if same_or_prefix {
            if new_path.disabled_nodes < old.disabled_nodes && new_path.pathkeys.starts_with(&old.pathkeys) {
                remove_old = true;
            } else if new_path.disabled_nodes > old.disabled_nodes && old.pathkeys.starts_with(&new_path.pathkeys) {
                reject_new = true;
            }
        }
        if reject_new {
            return;
        }
        if remove_old {
            rel.pathlist.remove(i);
            continue;
        }
        if (new_path.disabled_nodes, new_path.cost.total) >= (old.disabled_nodes, old.cost.total) {
            insert_at = i + 1;
        }
        i += 1;
    }
    rel.pathlist.insert(insert_at.min(rel.pathlist.len()), new_path);
}

/// Add a partial path to `rel.partial_pathlist` (PG `add_partial_path`).
fn add_setop_partial_path(rel: &mut SetOpRel, new_path: SetOpPath) {
    if !new_path.parallel_safe || !rel.consider_parallel || new_path.parallel_workers == 0 {
        return;
    }
    let mut i = 0;
    let mut insert_at = 0;
    while i < rel.partial_pathlist.len() {
        let old = &rel.partial_pathlist[i];
        let mut remove_old = false;
        let same_or_prefix = new_path.pathkeys.starts_with(&old.pathkeys) || old.pathkeys.starts_with(&new_path.pathkeys);
        if same_or_prefix {
            if new_path.disabled_nodes > old.disabled_nodes && old.pathkeys.starts_with(&new_path.pathkeys) {
                return;
            }
            if new_path.disabled_nodes < old.disabled_nodes && new_path.pathkeys.starts_with(&old.pathkeys) {
                remove_old = true;
            } else if new_path.cost.total > old.cost.total * STD_FUZZ_FACTOR && old.pathkeys.starts_with(&new_path.pathkeys) {
                return;
            } else if old.cost.total > new_path.cost.total * STD_FUZZ_FACTOR && new_path.pathkeys.starts_with(&old.pathkeys) {
                remove_old = true;
            }
        }
        if remove_old {
            rel.partial_pathlist.remove(i);
            continue;
        }
        if new_path.cost.total >= old.cost.total {
            insert_at = i + 1;
        }
        i += 1;
    }
    rel.partial_pathlist.insert(insert_at.min(rel.partial_pathlist.len()), new_path);
}

/// PG `set_cheapest` on `SetOpRel`.
fn set_cheapest_setop(rel: &mut SetOpRel) {
    let mut best: Option<&SetOpPath> = None;
    for path in &rel.pathlist {
        let wins = best.is_none_or(|old| {
            let ord = path
                .disabled_nodes
                .cmp(&old.disabled_nodes)
                .then_with(|| path.cost.total.total_cmp(&old.cost.total))
                .then_with(|| path.cost.startup.total_cmp(&old.cost.startup));
            match ord {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Equal => path.pathkeys.len() > old.pathkeys.len() && path.pathkeys.starts_with(&old.pathkeys),
                std::cmp::Ordering::Greater => false,
            }
        });
        if wins {
            best = Some(path);
        }
    }
    rel.cheapest_total_path = best.cloned();
}

/// PG `pathkeys_count_contained_in` for setop pathkey IDs.
fn pathkeys_count_contained_in(keys1: &[u32], keys2: &[u32]) -> (bool, usize) {
    let common = keys1.iter().zip(keys2).take_while(|(a, b)| a == b).count();
    (common == keys1.len(), common)
}

/// PG `get_cheapest_path_for_pathkeys` for setop paths.
fn get_cheapest_path_for_pathkeys<'a>(paths: &'a [SetOpPath], pathkeys: &[u32]) -> Option<&'a SetOpPath> {
    let mut matched: Option<&SetOpPath> = None;
    for path in paths {
        if let Some(m) = matched {
            let ord = m
                .disabled_nodes
                .cmp(&path.disabled_nodes)
                .then_with(|| m.cost.total.total_cmp(&path.cost.total))
                .then_with(|| m.cost.startup.total_cmp(&path.cost.startup));
            if ord.is_le() {
                continue;
            }
        }
        if path.pathkeys.starts_with(pathkeys) {
            matched = Some(path);
        }
    }
    matched
}

/// PG `tlist_same_datatypes` (non-resjunk entries, ignoring typmods when `check_typmod == false`).
fn tlist_same_datatypes(tlist: &[SetOpTargetEntry], col_types: &[TypeId]) -> bool {
    let live: Vec<&SetOpTargetEntry> = tlist.iter().filter(|t| !t.resjunk).collect();
    if live.len() != col_types.len() {
        return false;
    }
    live.iter().zip(col_types).all(|(t, ty)| t.expr.ty.oid == ty.oid)
}

/// PG `tlist_same_collations`.
fn tlist_same_collations(tlist: &[SetOpTargetEntry], col_collations: &[Oid]) -> bool {
    let live: Vec<&SetOpTargetEntry> = tlist.iter().filter(|t| !t.resjunk).collect();
    if live.len() != col_collations.len() {
        return false;
    }
    live.iter().zip(col_collations).all(|(t, coll)| t.expr.collation == *coll)
}

/// PG `grouping_is_sortable`.
fn grouping_is_sortable(group_list: &[SortGroupClause]) -> bool {
    group_list.iter().all(|g| g.sortop != 0)
}

/// PG `grouping_is_hashable`.
fn grouping_is_hashable(group_list: &[SortGroupClause]) -> bool {
    group_list.iter().all(|g| g.hashable)
}

/// Find the leftmost leaf subquery's `rtindex` (for output column names).
fn leftmost_leaf_rtindex(mut node: &SetOpTree) -> Result<u32> {
    while let SetOpTree::Op(op) = node {
        node = &op.larg;
    }
    match node {
        SetOpTree::Leaf(rtindex) => Ok(*rtindex),
        SetOpTree::Op(_) => Err(PgError::internal("set operation leftmost node is not a leaf")),
    }
}

/// PG `plan_set_operations`.
///
/// Plans the queries for a tree of set operations (UNION / INTERSECT / EXCEPT).
/// Returns an upper `SetOpRel` containing at least one path implementing the set-operation tree,
/// and populates `root.processed_tlist` with the output targetlist of the topmost setop node.
pub(crate) fn plan_set_operations(root: &mut SetOpRoot<'_, '_>) -> Result<SetOpRel> {
    let topop = root.topop.clone();
    let leftmost_rti = leftmost_leaf_rtindex(&topop.larg)?;
    let refnames_tlist = root
        .subqueries
        .get(leftmost_rti as usize)
        .and_then(|s| s.as_ref())
        .ok_or_else(|| PgError::internal("missing leftmost set operation subquery"))?
        .parse_target_list
        .clone();

    let (setop_rel, top_tlist) = if root.has_recursion {
        generate_recursion_path(&topop, root, &refnames_tlist)?
    } else {
        let child = recurse_set_operations(
            &SetOpTree::Op(Box::new(topop.clone())),
            root,
            None,
            &topop.col_types,
            &topop.col_collations,
            &refnames_tlist,
        )?;
        (child.rel, child.tlist)
    };

    root.processed_tlist = top_tlist;
    Ok(setop_rel)
}

pub(crate) fn check_types_hashable(st: &PlannerState<'_>, types: &[TypeId]) -> Result<bool> {
    for &ty in types {
        if !matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY) && !is_hashable(st.ctx.env, ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// PG `postprocess_setop_rel`.
fn postprocess_setop_rel(_root: &SetOpRoot<'_, '_>, rel: &mut SetOpRel) {
    set_cheapest_setop(rel);
}

/// PG `generate_setop_tlist`.
///
/// Generate the targetlist for a set-operation plan node, copying constants when `hack_constants` is set
/// and applying implicit coercions / collation relabels when types or collations differ.
fn generate_setop_tlist(
    col_types: &[TypeId],
    col_collations: &[Oid],
    varno: u32,
    hack_constants: bool,
    input_tlist: &[SetOpTargetEntry],
    refnames_tlist: &[SetOpTargetEntry],
    coerce_expr: Option<&dyn Fn(BoundExpr, TypeId) -> Result<BoundExpr>>,
) -> Result<(Vec<SetOpTargetEntry>, bool)> {
    let live_in: Vec<&SetOpTargetEntry> = input_tlist.iter().filter(|t| !t.resjunk).collect();
    let live_ref: Vec<&SetOpTargetEntry> = refnames_tlist.iter().filter(|t| !t.resjunk).collect();
    if live_in.len() != col_types.len() || live_ref.len() != col_types.len() || col_collations.len() != col_types.len() {
        return Err(PgError::internal("set operation targetlist arity mismatch"));
    }

    let mut tlist = Vec::with_capacity(col_types.len());
    let mut trivial_tlist = true;

    for (idx, (((&col_type, &col_coll), input_tle), ref_tle)) in col_types
        .iter()
        .zip(col_collations)
        .zip(&live_in)
        .zip(&live_ref)
        .enumerate()
    {
        let resno = (idx + 1) as i16;
        let mut expr = if hack_constants && matches!(input_tle.expr.kind, ExprKind::Const(_)) {
            input_tle.expr.clone()
        } else {
            BoundExpr::column(0, varno, input_tle.resno, input_tle.expr.ty).collated(input_tle.expr.collation)
        };

        if expr.ty.oid != col_type.oid {
            expr = if let Some(coerce) = coerce_expr {
                coerce(expr, col_type)?
            } else {
                let plan = CastPlan {
                    from: expr.ty,
                    to: col_type,
                    context: CastContext::Implicit,
                    steps: vec![CastStep::Relabel],
                };
                BoundExpr::new(
                    ExprKind::Cast(Box::new(CastExpr { arg: expr, plan, form: CoercionForm::Implicit })),
                    col_type,
                )
            };
            trivial_tlist = false;
        }

        if expr.collation != col_coll {
            let ty = expr.ty;
            let plan = CastPlan {
                from: ty,
                to: ty,
                context: CastContext::Implicit,
                steps: vec![CastStep::Relabel],
            };
            expr = BoundExpr::new(
                ExprKind::Cast(Box::new(CastExpr { arg: expr, plan, form: CoercionForm::Implicit })),
                ty,
            )
            .collated(col_coll);
            trivial_tlist = false;
        }

        tlist.push(SetOpTargetEntry {
            expr,
            resno,
            resname: ref_tle.resname.clone(),
            ressortgroupref: resno as u32,
            resjunk: false,
        });
    }

    Ok((tlist, trivial_tlist))
}

/// PG `generate_append_tlist`.
///
/// Generate the `varno = 0` targetlist for a set-operation Append node, reconciling typmods across inputs.
fn generate_append_tlist(
    col_types: &[TypeId],
    col_collations: &[Oid],
    input_tlists: &[&[SetOpTargetEntry]],
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<Vec<SetOpTargetEntry>> {
    let live_ref: Vec<&SetOpTargetEntry> = refnames_tlist.iter().filter(|t| !t.resjunk).collect();
    if live_ref.len() != col_types.len() || col_collations.len() != col_types.len() {
        return Err(PgError::internal("append targetlist arity mismatch"));
    }

    let mut col_typmods = vec![-1i32; col_types.len()];
    for (list_idx, subtlist) in input_tlists.iter().enumerate() {
        let live_sub: Vec<&SetOpTargetEntry> = subtlist.iter().filter(|t| !t.resjunk).collect();
        if live_sub.len() != col_types.len() {
            return Err(PgError::internal("append input targetlist arity mismatch"));
        }
        for (col_idx, (subtle, &col_type)) in live_sub.iter().zip(col_types).enumerate() {
            if subtle.expr.ty.oid == col_type.oid {
                let subtypmod = subtle.expr.ty.typmod;
                if list_idx == 0 {
                    col_typmods[col_idx] = subtypmod;
                } else if subtypmod != col_typmods[col_idx] {
                    col_typmods[col_idx] = -1;
                }
            } else {
                col_typmods[col_idx] = -1;
            }
        }
    }

    let mut tlist = Vec::with_capacity(col_types.len());
    for (idx, (((&col_type, &col_typmod), &col_coll), ref_tle)) in col_types
        .iter()
        .zip(&col_typmods)
        .zip(col_collations)
        .zip(&live_ref)
        .enumerate()
    {
        let resno = (idx + 1) as i16;
        let ty = TypeId { oid: col_type.oid, typmod: col_typmod };
        let expr = BoundExpr::column(0, 0, resno, ty).collated(col_coll);
        tlist.push(SetOpTargetEntry {
            expr,
            resno,
            resname: ref_tle.resname.clone(),
            ressortgroupref: resno as u32,
            resjunk: false,
        });
    }

    Ok(tlist)
}

/// PG `generate_setop_grouplist`.
///
/// Copy `op.group_clauses` and assign each clause's `tle_sort_group_ref` from the corresponding
/// targetlist entry.
fn generate_setop_grouplist(op: &SetOperationStmt, targetlist: &[SetOpTargetEntry]) -> Result<Vec<SortGroupClause>> {
    let mut grouplist = op.group_clauses.clone();
    if grouplist.len() != targetlist.len() {
        return Err(PgError::internal("setop groupClauses length mismatch"));
    }
    for (sgc, tle) in grouplist.iter_mut().zip(targetlist) {
        if tle.resjunk || tle.ressortgroupref != tle.resno as u32 || sgc.tle_sort_group_ref != 0 {
            return Err(PgError::internal("invalid setop targetlist or groupClause"));
        }
        sgc.tle_sort_group_ref = tle.ressortgroupref;
    }
    Ok(grouplist)
}
