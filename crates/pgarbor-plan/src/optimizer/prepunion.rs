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

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind};
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::compare::is_hashable;
use pgarbor_types::oids;
use pgarbor_types::TypeId;

use super::relids::Relids;
use crate::context::PlannerState;
use crate::cost::{cpu_operator_cost, cpu_tuple_cost};
use crate::plan::SetOpCmd;
use crate::relstats::clamp_rows;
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

/// PG `recurse_set_operations`.
///
/// Recursively handle one step in a tree of set operations.
/// For leaf `RangeTblRef` nodes, plans the subquery without populating `rel.pathlist`
/// (the caller builds `SubqueryScan` paths via `build_setop_child_paths`).
/// For `SetOperationStmt` nodes, builds paths via `generate_union_paths` or `generate_nonunion_paths`,
/// inserting a projection if output types/collations do not match caller requirements.
fn recurse_set_operations(
    set_op: &SetOpTree,
    root: &mut SetOpRoot<'_, '_>,
    parent_op: Option<&SetOperationStmt>,
    col_types: &[TypeId],
    col_collations: &[Oid],
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<ChildResult> {
    pgarbor_common::stack::check()?;

    match set_op {
        SetOpTree::Leaf(rtindex) => {
            let subroot = if let Some(plan_leaf) = root.plan_leaf.as_deref_mut() {
                plan_leaf(*rtindex, parent_op, root.tuple_fraction)?
            } else {
                root.subqueries
                    .get(*rtindex as usize)
                    .and_then(|s| s.clone())
                    .ok_or_else(|| PgError::internal(format!("missing setop leaf subquery {rtindex}")))?
            };

            if root.has_outer_plan_params {
                return Err(PgError::internal("unexpected outer reference in set operation subquery"));
            }

            let (tlist, trivial_tlist) = generate_setop_tlist(
                col_types,
                col_collations,
                *rtindex,
                true,
                &subroot.processed_tlist,
                refnames_tlist,
                root.coerce_expr,
            )?;

            let rel = SetOpRel {
                is_subquery: true,
                relids: Relids::one(*rtindex),
                rows: subroot.cheapest_total_path.as_ref().map_or(1.0, |p| p.rows),
                consider_parallel: subroot.consider_parallel,
                consider_startup: root.tuple_fraction > 0.0,
                has_lateral_refs: subroot.has_lateral_refs,
                reltarget: tlist.clone(),
                pathlist: Vec::new(),
                partial_pathlist: Vec::new(),
                cheapest_total_path: None,
                subroot: Some(subroot),
            };
            Ok(ChildResult { rel, tlist, trivial_tlist })
        }
        SetOpTree::Op(op) => {
            let (mut rel, mut tlist) = if op.op == SetOpKind::Union {
                generate_union_paths(op, root, refnames_tlist)?
            } else {
                generate_nonunion_paths(op, root, refnames_tlist)?
            };
            let mut is_trivial = true;

            // If necessary, add a projection to match caller-requested column types and collations.
            if !tlist_same_datatypes(&tlist, col_types) || !tlist_same_collations(&tlist, col_collations) {
                let (projected, trivial) = generate_setop_tlist(
                    col_types,
                    col_collations,
                    0,
                    false,
                    &tlist,
                    refnames_tlist,
                    root.coerce_expr,
                )?;
                tlist = projected;
                is_trivial = trivial;
                rel.reltarget.clone_from(&tlist);

                for path in &mut rel.pathlist {
                    let sub = path.clone();
                    path.kind = SetOpPathKind::Projection { subpath: Box::new(sub), tlist: tlist.clone() };
                }
                for path in &mut rel.partial_pathlist {
                    let sub = path.clone();
                    path.kind = SetOpPathKind::Projection { subpath: Box::new(sub), tlist: tlist.clone() };
                }
            }

            postprocess_setop_rel(root, &mut rel);
            Ok(ChildResult { rel, tlist, trivial_tlist: is_trivial })
        }
    }
}

/// PG `generate_recursion_path`.
///
/// Generate paths for a recursive UNION node. Only `UNION` / `UNION ALL` may be recursive,
/// and non-ALL recursive UNION requires all column datatypes to be hashable.
fn generate_recursion_path(
    set_op: &SetOperationStmt,
    root: &mut SetOpRoot<'_, '_>,
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<(SetOpRel, Vec<SetOpTargetEntry>)> {
    if set_op.op != SetOpKind::Union {
        return Err(PgError::internal("only UNION queries can be recursive"));
    }
    if root.wt_param_id < 0 {
        return Err(PgError::internal("recursive UNION missing worktable param id"));
    }

    // Process left (non-recursive) and right (recursive) inputs separately.
    let mut left = recurse_set_operations(
        &set_op.larg,
        root,
        None,
        &set_op.col_types,
        &set_op.col_collations,
        refnames_tlist,
    )?;
    if left.rel.is_subquery {
        build_setop_child_paths(root, &mut left.rel, left.trivial_tlist, &left.tlist, &[], None)?;
    }
    let lpath = left
        .rel
        .cheapest_total_path
        .clone()
        .ok_or_else(|| PgError::internal("recursive UNION left input has no path"))?;

    root.non_recursive_path = Some(lpath.clone());
    let mut right = recurse_set_operations(
        &set_op.rarg,
        root,
        None,
        &set_op.col_types,
        &set_op.col_collations,
        refnames_tlist,
    )?;
    if right.rel.is_subquery {
        build_setop_child_paths(root, &mut right.rel, right.trivial_tlist, &right.tlist, &[], None)?;
    }
    let rpath = right
        .rel
        .cheapest_total_path
        .clone()
        .ok_or_else(|| PgError::internal("recursive UNION right input has no path"))?;
    root.non_recursive_path = None;

    let tlist = generate_append_tlist(
        &set_op.col_types,
        &set_op.col_collations,
        &[&left.tlist, &right.tlist],
        refnames_tlist,
    )?;

    let mut result_rel = SetOpRel {
        is_subquery: false,
        relids: left.rel.relids.or(right.rel.relids),
        rows: lpath.rows + rpath.rows * 10.0,
        consider_parallel: false,
        consider_startup: false,
        has_lateral_refs: false,
        reltarget: tlist.clone(),
        pathlist: Vec::new(),
        partial_pathlist: Vec::new(),
        cheapest_total_path: None,
        subroot: None,
    };

    let (group_list, num_groups) = if set_op.all {
        (Vec::new(), 0.0)
    } else {
        let group_list = generate_setop_grouplist(set_op, &tlist)?;
        let hashable = grouping_is_hashable(&group_list)
            || (group_list.is_empty() && check_types_hashable(root.st, &set_op.col_types)?);
        if !hashable {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "could not implement recursive UNION")
                .with_detail("All column datatypes must be hashable."));
        }
        (group_list, lpath.rows + rpath.rows * 10.0)
    };

    let cost = Cost {
        startup: lpath.cost.startup,
        total: lpath.cost.total + rpath.cost.total + cpu_tuple_cost() * (lpath.rows + rpath.rows * 10.0),
    };
    let rows = clamp_rows(lpath.rows + rpath.rows * 10.0);
    let width = lpath.width.max(rpath.width);
    let disabled_nodes = lpath.disabled_nodes + rpath.disabled_nodes;
    let path = SetOpPath {
        kind: SetOpPathKind::RecursiveUnion {
            lpath: Box::new(lpath),
            rpath: Box::new(rpath),
            group_list,
            wt_param_id: root.wt_param_id,
            num_groups,
        },
        cost,
        rows,
        width,
        disabled_nodes,
        pathkeys: Vec::new(),
        parallel_safe: false,
        parallel_workers: 0,
    };
    add_setop_path(&mut result_rel, path);
    postprocess_setop_rel(root, &mut result_rel);
    Ok((result_rel, tlist))
}

pub(crate) fn check_types_hashable(st: &PlannerState<'_>, types: &[TypeId]) -> Result<bool> {
    for &ty in types {
        if !matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY) && !is_hashable(st.ctx.env, ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// PG `build_setop_child_paths`.
///
/// Build `SubqueryScan` paths for a leaf `RTE_SUBQUERY` set-operation child relation,
/// including sorted / incrementally sorted paths when `interesting_pathkeys` is non-empty,
/// and the cheapest partial path when parallel-safe and non-lateral.
fn build_setop_child_paths(
    root: &SetOpRoot<'_, '_>,
    rel: &mut SetOpRel,
    trivial_tlist: bool,
    _child_tlist: &[SetOpTargetEntry],
    interesting_pathkeys: &[u32],
    num_groups_out: Option<&mut f64>,
) -> Result<()> {
    let subroot = rel
        .subroot
        .clone()
        .ok_or_else(|| PgError::internal("build_setop_child_paths called on non-subquery rel"))?;
    let cheapest_input = subroot
        .cheapest_total_path
        .as_ref()
        .or_else(|| subroot.paths.first())
        .ok_or_else(|| PgError::internal("setop subquery has no paths"))?;

    rel.consider_parallel = subroot.consider_parallel;
    rel.rows = cheapest_input.rows;
    let enable_incremental_sort = root.st.ctx.options.enable_incremental_sort;
    let setop_pathkeys = &subroot.setop_pathkeys;
    let rtindex = rel.relids.single().unwrap_or(0);

    for subpath in &subroot.paths {
        let is_cheapest = subpath == cheapest_input;
        if is_cheapest {
            add_setop_path(
                rel,
                SetOpPath {
                    kind: SetOpPathKind::SubqueryScan {
                        rtindex,
                        subpath: Box::new(subpath.clone()),
                        trivial_tlist,
                    },
                    cost: subpath.cost,
                    rows: subpath.rows,
                    width: subpath.width,
                    disabled_nodes: subpath.disabled_nodes,
                    pathkeys: subpath.pathkeys.clone(),
                    parallel_safe: subpath.parallel_safe,
                    parallel_workers: 0,
                },
            );
        }

        if interesting_pathkeys.is_empty() {
            continue;
        }

        let (is_sorted, presorted_keys) = pathkeys_count_contained_in(setop_pathkeys, &subpath.pathkeys);
        let candidate = if is_sorted {
            subpath.clone()
        } else {
            if !is_cheapest && (presorted_keys == 0 || !enable_incremental_sort) {
                continue;
            }
            if presorted_keys == 0 || !enable_incremental_sort {
                SetOpPath {
                    kind: SetOpPathKind::Sort {
                        subpath: Box::new(subpath.clone()),
                        pathkeys: setop_pathkeys.clone(),
                        limit_tuples: subroot.limit_tuples,
                    },
                    cost: Cost {
                        startup: subpath.cost.total + cpu_operator_cost() * subpath.rows * (subpath.rows.max(2.0)).log2(),
                        total: subpath.cost.total + cpu_operator_cost() * subpath.rows * (subpath.rows.max(2.0)).log2() + cpu_tuple_cost() * subpath.rows,
                    },
                    rows: subpath.rows,
                    width: subpath.width,
                    disabled_nodes: subpath.disabled_nodes + u32::from(!root.st.ctx.options.enable_sort),
                    pathkeys: setop_pathkeys.clone(),
                    parallel_safe: subpath.parallel_safe,
                    parallel_workers: 0,
                }
            } else {
                SetOpPath {
                    kind: SetOpPathKind::IncrementalSort {
                        subpath: Box::new(subpath.clone()),
                        pathkeys: setop_pathkeys.clone(),
                        presorted_keys,
                        limit_tuples: subroot.limit_tuples,
                    },
                    cost: Cost {
                        startup: subpath.cost.startup + cpu_operator_cost() * subpath.rows.max(1.0),
                        total: subpath.cost.total + cpu_operator_cost() * subpath.rows * 1.5,
                    },
                    rows: subpath.rows,
                    width: subpath.width,
                    disabled_nodes: subpath.disabled_nodes + u32::from(!root.st.ctx.options.enable_sort),
                    pathkeys: setop_pathkeys.clone(),
                    parallel_safe: subpath.parallel_safe,
                    parallel_workers: 0,
                }
            }
        };

        if candidate != *cheapest_input {
            add_setop_path(
                rel,
                SetOpPath {
                    kind: SetOpPathKind::SubqueryScan {
                        rtindex,
                        subpath: Box::new(candidate.clone()),
                        trivial_tlist,
                    },
                    cost: candidate.cost,
                    rows: candidate.rows,
                    width: candidate.width,
                    disabled_nodes: candidate.disabled_nodes,
                    pathkeys: candidate.pathkeys,
                    parallel_safe: candidate.parallel_safe,
                    parallel_workers: 0,
                },
            );
        }
    }

    if rel.consider_parallel && !rel.has_lateral_refs
        && let Some(partial_subpath) = subroot.partial_paths.first() {
            add_setop_partial_path(
                rel,
                SetOpPath {
                    kind: SetOpPathKind::SubqueryScan {
                        rtindex,
                        subpath: Box::new(partial_subpath.clone()),
                        trivial_tlist,
                    },
                    cost: partial_subpath.cost,
                    rows: partial_subpath.rows,
                    width: partial_subpath.width,
                    disabled_nodes: partial_subpath.disabled_nodes,
                    pathkeys: Vec::new(),
                    parallel_safe: partial_subpath.parallel_safe,
                    parallel_workers: partial_subpath.parallel_workers,
                },
            );
        }

    postprocess_setop_rel(root, rel);

    if let Some(out_groups) = num_groups_out {
        let rows = rel.cheapest_total_path.as_ref().map_or(rel.rows, |p| p.rows);
        *out_groups = if subroot.has_grouping_or_distinct {
            rows
        } else if let Some(est) = root.estimate_groups {
            est(&subroot, rows)
        } else {
            subroot.estimated_groups.unwrap_or(rows)
        };
    }

    Ok(())
}

/// PG `generate_union_paths`.
///
/// Generate paths for a `UNION` or `UNION ALL` node, including `Append`, parallel `Append` + `Gather`,
/// `HashAgg`, `Sort -> Unique`, and `MergeAppend -> Unique` when all children expose matching pathkeys.
fn generate_union_paths(
    op: &SetOperationStmt,
    root: &mut SetOpRoot<'_, '_>,
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<(SetOpRel, Vec<SetOpTargetEntry>)> {
    let mut children = plan_union_children(root, op, refnames_tlist)?;
    let tlist_refs: Vec<&[SetOpTargetEntry]> = children.iter().map(|c| c.tlist.as_slice()).collect();
    let tlist = generate_append_tlist(&op.col_types, &op.col_collations, &tlist_refs, refnames_tlist)?;

    let mut group_list = Vec::new();
    let mut try_sorted = false;
    let mut union_pathkeys: Vec<u32> = Vec::new();

    if !op.all {
        group_list = generate_setop_grouplist(op, &tlist)?;
        if grouping_is_sortable(&op.group_clauses) {
            try_sorted = true;
            union_pathkeys = group_list.iter().map(|g| g.tle_sort_group_ref).collect();
            root.query_pathkeys.clone_from(&union_pathkeys);
        }
    }

    for child in &mut children {
        if child.rel.is_subquery {
            build_setop_child_paths(root, &mut child.rel, child.trivial_tlist, &child.tlist, &union_pathkeys, None)?;
        }
    }

    let mut cheapest_pathlist = Vec::with_capacity(children.len());
    let mut ordered_pathlist = Vec::with_capacity(children.len());
    let mut partial_pathlist = Vec::with_capacity(children.len());
    let mut partial_paths_valid = true;
    let mut consider_parallel = true;
    let mut relids = Relids::EMPTY;

    for child in &children {
        let cheapest = child
            .rel
            .cheapest_total_path
            .clone()
            .ok_or_else(|| PgError::internal("UNION child has no cheapest path"))?;
        cheapest_pathlist.push(cheapest);

        if try_sorted {
            if let Some(ordered_path) = get_cheapest_path_for_pathkeys(&child.rel.pathlist, &union_pathkeys) {
                ordered_pathlist.push(ordered_path.clone());
            } else {
                try_sorted = false;
            }
        }

        if consider_parallel {
            if !child.rel.consider_parallel {
                consider_parallel = false;
                partial_paths_valid = false;
            } else if let Some(first_partial) = child.rel.partial_pathlist.first() {
                partial_pathlist.push(first_partial.clone());
            } else {
                partial_paths_valid = false;
            }
        }

        relids = relids.or(child.rel.relids);
    }

    let mut result_rel = SetOpRel {
        is_subquery: false,
        relids,
        rows: 0.0,
        consider_parallel,
        consider_startup: root.tuple_fraction > 0.0,
        has_lateral_refs: false,
        reltarget: tlist.clone(),
        pathlist: Vec::new(),
        partial_pathlist: Vec::new(),
        cheapest_total_path: None,
        subroot: None,
    };

    let apath = make_append_path(&cheapest_pathlist, 0, false, 0, Vec::new());
    result_rel.rows = apath.rows;

    let parallel_opts = &root.st.ctx.options.parallel;
    let gpath = if partial_paths_valid && !partial_pathlist.is_empty() && parallel_opts.workers_per_gather > 0 {
        let workers = parallel_append_workers(&partial_pathlist, parallel_opts.append, parallel_opts.workers_per_gather);
        if workers > 0 {
            let div = parallel_divisor(parallel_opts.leader_participation, workers);
            let mut papath = make_append_path(&partial_pathlist, 0, parallel_opts.append, workers, Vec::new());
            if parallel_opts.append {
                let mut rows = 0.0;
                for sub in &partial_pathlist {
                    let sub_div = parallel_divisor(parallel_opts.leader_participation, sub.parallel_workers);
                    rows = clamp_rows(rows + sub.rows * (sub_div / div));
                }
                papath.rows = rows;
            }
            let gather_rows = clamp_rows(papath.rows * div);
            let startup = papath.cost.startup + parallel_opts.setup_cost;
            let total = startup + (papath.cost.total - papath.cost.startup) + parallel_opts.tuple_cost * gather_rows;
            Some(SetOpPath {
                kind: SetOpPathKind::Gather { subpath: Box::new(papath.clone()), workers },
                cost: Cost { startup, total },
                rows: gather_rows,
                width: papath.width,
                disabled_nodes: papath.disabled_nodes,
                pathkeys: Vec::new(),
                parallel_safe: false,
                parallel_workers: 0,
            })
        } else {
            None
        }
    } else {
        None
    };

    if !op.all {
        let d_num_groups = apath.rows;
        let can_sort = grouping_is_sortable(&group_list);
        let can_hash = grouping_is_hashable(&group_list);
        let hash_disabled = u32::from(!root.st.ctx.options.enable_hashagg);
        let sort_disabled = u32::from(!root.st.ctx.options.enable_sort);
        let n_cols = tlist.len();

        if can_hash {
            add_setop_path(
                &mut result_rel,
                SetOpPath {
                    kind: SetOpPathKind::AggHashed {
                        subpath: Box::new(apath.clone()),
                        group_list: group_list.clone(),
                        num_groups: d_num_groups,
                    },
                    cost: apath.cost.hashed(apath.rows, d_num_groups, n_cols, 0.0),
                    rows: d_num_groups,
                    width: apath.width,
                    disabled_nodes: apath.disabled_nodes + hash_disabled,
                    pathkeys: Vec::new(),
                    parallel_safe: false,
                    parallel_workers: 0,
                },
            );
            if let Some(gp) = &gpath {
                add_setop_path(
                    &mut result_rel,
                    SetOpPath {
                        kind: SetOpPathKind::AggHashed {
                            subpath: Box::new(gp.clone()),
                            group_list: group_list.clone(),
                            num_groups: d_num_groups,
                        },
                        cost: gp.cost.hashed(gp.rows, d_num_groups, n_cols, 0.0),
                        rows: d_num_groups,
                        width: gp.width,
                        disabled_nodes: gp.disabled_nodes + hash_disabled,
                        pathkeys: Vec::new(),
                        parallel_safe: false,
                        parallel_workers: 0,
                    },
                );
            }
        }

        if can_sort {
            let mut path = apath.clone();
            if !group_list.is_empty() {
                path = SetOpPath {
                    kind: SetOpPathKind::Sort {
                        subpath: Box::new(path.clone()),
                        pathkeys: union_pathkeys.clone(),
                        limit_tuples: -1.0,
                    },
                    cost: Cost {
                        startup: path.cost.total + cpu_operator_cost() * path.rows * path.rows.max(2.0).log2(),
                        total: path.cost.total + cpu_operator_cost() * path.rows * path.rows.max(2.0).log2() + cpu_tuple_cost() * path.rows,
                    },
                    rows: path.rows,
                    width: path.width,
                    disabled_nodes: path.disabled_nodes + sort_disabled,
                    pathkeys: union_pathkeys.clone(),
                    parallel_safe: path.parallel_safe,
                    parallel_workers: 0,
                };
            }
            let nkeys = path.pathkeys.len();
            add_setop_path(
                &mut result_rel,
                SetOpPath {
                    kind: SetOpPathKind::UpperUnique {
                        subpath: Box::new(path.clone()),
                        num_cols: nkeys,
                        num_groups: d_num_groups,
                    },
                    cost: Cost { total: path.cost.total + cpu_operator_cost() * path.rows * nkeys as f64, ..path.cost },
                    rows: d_num_groups,
                    width: path.width,
                    disabled_nodes: path.disabled_nodes,
                    pathkeys: path.pathkeys,
                    parallel_safe: path.parallel_safe,
                    parallel_workers: 0,
                },
            );

            if let Some(gp) = &gpath {
                let sp = SetOpPath {
                    kind: SetOpPathKind::Sort {
                        subpath: Box::new(gp.clone()),
                        pathkeys: union_pathkeys.clone(),
                        limit_tuples: -1.0,
                    },
                    cost: Cost {
                        startup: gp.cost.total + cpu_operator_cost() * gp.rows * gp.rows.max(2.0).log2(),
                        total: gp.cost.total + cpu_operator_cost() * gp.rows * gp.rows.max(2.0).log2() + cpu_tuple_cost() * gp.rows,
                    },
                    rows: gp.rows,
                    width: gp.width,
                    disabled_nodes: gp.disabled_nodes + sort_disabled,
                    pathkeys: union_pathkeys.clone(),
                    parallel_safe: false,
                    parallel_workers: 0,
                };
                let nkeys = sp.pathkeys.len();
                add_setop_path(
                    &mut result_rel,
                    SetOpPath {
                        kind: SetOpPathKind::UpperUnique {
                            subpath: Box::new(sp.clone()),
                            num_cols: nkeys,
                            num_groups: d_num_groups,
                        },
                        cost: Cost { total: sp.cost.total + cpu_operator_cost() * sp.rows * nkeys as f64, ..sp.cost },
                        rows: d_num_groups,
                        width: sp.width,
                        disabled_nodes: sp.disabled_nodes,
                        pathkeys: sp.pathkeys,
                        parallel_safe: false,
                        parallel_workers: 0,
                    },
                );
            }
        }

        if try_sorted && !group_list.is_empty() {
            let mapath = make_merge_append_path(&ordered_pathlist, union_pathkeys.clone());
            add_setop_path(
                &mut result_rel,
                SetOpPath {
                    kind: SetOpPathKind::UpperUnique {
                        subpath: Box::new(mapath.clone()),
                        num_cols: tlist.len(),
                        num_groups: d_num_groups,
                    },
                    cost: Cost { total: mapath.cost.total + cpu_operator_cost() * mapath.rows * tlist.len() as f64, ..mapath.cost },
                    rows: d_num_groups,
                    width: mapath.width,
                    disabled_nodes: mapath.disabled_nodes,
                    pathkeys: mapath.pathkeys,
                    parallel_safe: mapath.parallel_safe,
                    parallel_workers: 0,
                },
            );
        }
    } else {
        add_setop_path(&mut result_rel, apath);
        if let Some(gp) = gpath {
            add_setop_path(&mut result_rel, gp);
        }
    }

    Ok((result_rel, tlist))
}

fn make_append_path(subpaths: &[SetOpPath], first_partial_path: usize, parallel_aware: bool, parallel_workers: u32, pathkeys: Vec<u32>) -> SetOpPath {
    let rows: f64 = subpaths.iter().map(|p| p.rows).sum();
    let width = subpaths.iter().map(|p| p.width).fold(0.0, f64::max);
    let disabled_nodes: u32 = subpaths.iter().map(|p| p.disabled_nodes).sum();
    let startup = subpaths.first().map_or(0.0, |p| p.cost.startup);
    let total = subpaths.iter().map(|p| p.cost.total).sum::<f64>() + cpu_tuple_cost() * APPEND_CPU_COST_MULTIPLIER * rows;
    let parallel_safe = subpaths.iter().all(|p| p.parallel_safe);
    SetOpPath {
        kind: SetOpPathKind::Append {
            subpaths: subpaths.to_vec(),
            first_partial_path,
            parallel_aware,
            parallel_workers,
        },
        cost: Cost { startup, total },
        rows,
        width,
        disabled_nodes,
        pathkeys,
        parallel_safe,
        parallel_workers,
    }
}

fn make_merge_append_path(subpaths: &[SetOpPath], pathkeys: Vec<u32>) -> SetOpPath {
    let rows: f64 = subpaths.iter().map(|p| p.rows).sum();
    let width = subpaths.iter().map(|p| p.width).fold(0.0, f64::max);
    let disabled_nodes: u32 = subpaths.iter().map(|p| p.disabled_nodes).sum();
    let streams = (subpaths.len() as f64).max(2.0);
    let compare = 2.0 * cpu_operator_cost() * streams.log2();
    let startup = subpaths.iter().map(|p| p.cost.startup).sum::<f64>() + compare * streams;
    let total = subpaths.iter().map(|p| p.cost.total).sum::<f64>()
        + cpu_tuple_cost() * APPEND_CPU_COST_MULTIPLIER * rows
        + compare * streams
        + compare * rows;
    let parallel_safe = subpaths.iter().all(|p| p.parallel_safe);
    SetOpPath {
        kind: SetOpPathKind::MergeAppend {
            subpaths: subpaths.to_vec(),
            pathkeys: pathkeys.clone(),
        },
        cost: Cost { startup, total },
        rows,
        width,
        disabled_nodes,
        pathkeys,
        parallel_safe,
        parallel_workers: 0,
    }
}

/// PG `generate_nonunion_paths`.
///
/// Generate paths for an `INTERSECT`, `INTERSECT ALL`, `EXCEPT`, or `EXCEPT ALL` node.
fn generate_nonunion_paths(
    op: &SetOperationStmt,
    root: &mut SetOpRoot<'_, '_>,
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<(SetOpRel, Vec<SetOpTargetEntry>)> {
    // Tell children to fetch all tuples.
    let save_fraction = root.tuple_fraction;
    root.tuple_fraction = 0.0;

    let mut left = recurse_set_operations(
        &op.larg,
        root,
        Some(op),
        &op.col_types,
        &op.col_collations,
        refnames_tlist,
    )?;
    let mut right = recurse_set_operations(
        &op.rarg,
        root,
        Some(op),
        &op.col_types,
        &op.col_collations,
        refnames_tlist,
    )?;

    let (tlist, _trivial) = generate_setop_tlist(
        &op.col_types,
        &op.col_collations,
        0,
        false,
        &left.tlist,
        refnames_tlist,
        root.coerce_expr,
    )?;

    let group_list = generate_setop_grouplist(op, &tlist)?;
    let can_sort = grouping_is_sortable(&group_list);
    let can_hash = grouping_is_hashable(&group_list);
    if !can_sort && !can_hash {
        let name = if op.op == SetOpKind::Intersect { "INTERSECT" } else { "EXCEPT" };
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("could not implement {name}"))
            .with_detail("Some of the datatypes only support hashing, while others only support sorting."));
    }

    let nonunion_pathkeys = if can_sort {
        let keys: Vec<u32> = group_list.iter().map(|g| g.tle_sort_group_ref).collect();
        root.query_pathkeys.clone_from(&keys);
        keys
    } else {
        Vec::new()
    };

    let mut d_left_groups = left.rel.rows;
    if left.rel.is_subquery {
        build_setop_child_paths(
            root,
            &mut left.rel,
            left.trivial_tlist,
            &left.tlist,
            &nonunion_pathkeys,
            Some(&mut d_left_groups),
        )?;
    }
    let mut d_right_groups = right.rel.rows;
    if right.rel.is_subquery {
        build_setop_child_paths(
            root,
            &mut right.rel,
            right.trivial_tlist,
            &right.tlist,
            &nonunion_pathkeys,
            Some(&mut d_right_groups),
        )?;
    }

    root.tuple_fraction = save_fraction;

    // For INTERSECT, put the smaller input first to shrink the hash table and maximize empty-input fast path.
    if op.op != SetOpKind::Except && d_left_groups > d_right_groups {
        std::mem::swap(&mut left, &mut right);
        std::mem::swap(&mut d_left_groups, &mut d_right_groups);
    }

    let lpath = left
        .rel
        .cheapest_total_path
        .clone()
        .ok_or_else(|| PgError::internal("setop left input has no path"))?;
    let rpath = right
        .rel
        .cheapest_total_path
        .clone()
        .ok_or_else(|| PgError::internal("setop right input has no path"))?;

    let (d_num_groups, d_num_output_rows) = if op.op == SetOpKind::Except {
        (d_left_groups, if op.all { lpath.rows } else { d_left_groups })
    } else {
        (d_left_groups, if op.all { lpath.rows.min(rpath.rows) } else { d_left_groups })
    };

    let cmd = match op.op {
        SetOpKind::Intersect => {
            if op.all { SetOpCmd::IntersectAll } else { SetOpCmd::Intersect }
        }
        SetOpKind::Except => {
            if op.all { SetOpCmd::ExceptAll } else { SetOpCmd::Except }
        }
        SetOpKind::Union => return Err(PgError::internal("UNION passed to generate_nonunion_paths")),
    };

    let mut result_rel = SetOpRel {
        is_subquery: false,
        relids: left.rel.relids.or(right.rel.relids),
        rows: d_num_output_rows,
        consider_parallel: false,
        consider_startup: false,
        has_lateral_refs: false,
        reltarget: tlist.clone(),
        pathlist: Vec::new(),
        partial_pathlist: Vec::new(),
        cheapest_total_path: None,
        subroot: None,
    };

    let ncols = tlist.len() as f64;
    if can_hash {
        let startup = lpath.cost.total + rpath.cost.total + cpu_operator_cost() * (lpath.rows + rpath.rows) * ncols;
        let disabled = lpath.disabled_nodes + rpath.disabled_nodes + u32::from(!root.st.ctx.options.enable_hashagg);
        add_setop_path(
            &mut result_rel,
            SetOpPath {
                kind: SetOpPathKind::SetOp {
                    cmd,
                    strategy: SetOpStrategy::Hashed,
                    lpath: Box::new(lpath.clone()),
                    rpath: Box::new(rpath.clone()),
                    group_list: group_list.clone(),
                    num_groups: d_num_groups,
                    num_output_rows: d_num_output_rows,
                },
                cost: Cost { startup, total: startup + cpu_operator_cost() * d_num_output_rows },
                rows: d_num_output_rows,
                width: lpath.width,
                disabled_nodes: disabled,
                pathkeys: Vec::new(),
                parallel_safe: false,
                parallel_workers: 0,
            },
        );
    }

    if can_sort {
        let ensure_sorted = |rel: &SetOpRel, cheapest: &SetOpPath| -> SetOpPath {
            if cheapest.pathkeys.starts_with(&nonunion_pathkeys) {
                cheapest.clone()
            } else if let Some(presorted) = get_cheapest_path_for_pathkeys(&rel.pathlist, &nonunion_pathkeys) {
                presorted.clone()
            } else {
                SetOpPath {
                    kind: SetOpPathKind::Sort {
                        subpath: Box::new(cheapest.clone()),
                        pathkeys: nonunion_pathkeys.clone(),
                        limit_tuples: -1.0,
                    },
                    cost: Cost {
                        startup: cheapest.cost.total + cpu_operator_cost() * cheapest.rows * cheapest.rows.max(2.0).log2(),
                        total: cheapest.cost.total + cpu_operator_cost() * cheapest.rows * cheapest.rows.max(2.0).log2() + cpu_tuple_cost() * cheapest.rows,
                    },
                    rows: cheapest.rows,
                    width: cheapest.width,
                    disabled_nodes: cheapest.disabled_nodes + u32::from(!root.st.ctx.options.enable_sort),
                    pathkeys: nonunion_pathkeys.clone(),
                    parallel_safe: cheapest.parallel_safe,
                    parallel_workers: 0,
                }
            }
        };
        let slpath = ensure_sorted(&left.rel, &lpath);
        let srpath = ensure_sorted(&right.rel, &rpath);
        let total = slpath.cost.total + srpath.cost.total + cpu_operator_cost() * (slpath.rows + srpath.rows) * ncols + cpu_operator_cost() * d_num_output_rows;
        add_setop_path(
            &mut result_rel,
            SetOpPath {
                kind: SetOpPathKind::SetOp {
                    cmd,
                    strategy: SetOpStrategy::Sorted,
                    lpath: Box::new(slpath.clone()),
                    rpath: Box::new(srpath.clone()),
                    group_list,
                    num_groups: d_num_groups,
                    num_output_rows: d_num_output_rows,
                },
                cost: Cost { startup: slpath.cost.startup + srpath.cost.startup, total },
                rows: d_num_output_rows,
                width: slpath.width,
                disabled_nodes: slpath.disabled_nodes + srpath.disabled_nodes,
                pathkeys: nonunion_pathkeys,
                parallel_safe: false,
                parallel_workers: 0,
            },
        );
    }

    Ok((result_rel, tlist))
}

/// PG `plan_union_children`.
///
/// Pull up children of a UNION node that are identically-propertied UNIONs (and UNION ALL under UNION),
/// returning planned child results in left-to-right order.
fn plan_union_children(
    root: &mut SetOpRoot<'_, '_>,
    top_union: &SetOperationStmt,
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<Vec<ChildResult>> {
    let mut pending: Vec<&SetOpTree> = Vec::new();
    let mut result = Vec::new();
    let owned_top = SetOpTree::Op(Box::new(top_union.clone()));
    pending.push(&owned_top);

    while let Some(set_op) = pending.pop() {
        if let SetOpTree::Op(op) = set_op
            && op.op == top_union.op
                && same_union_signature(
                    op.all,
                    top_union.all,
                    &op.col_types,
                    &top_union.col_types,
                    &op.col_collations,
                    &top_union.col_collations,
                )
            {
                // Push rarg then larg so larg is popped first (left-to-right order, matching PG lcons).
                pending.push(&op.rarg);
                pending.push(&op.larg);
                continue;
            }

        let parent_op = if top_union.all { None } else { Some(top_union) };
        let child = recurse_set_operations(
            set_op,
            root,
            parent_op,
            &top_union.col_types,
            &top_union.col_collations,
            refnames_tlist,
        )?;
        result.push(child);
    }

    Ok(result)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::testing;
    use pgarbor_types::Datum;

    fn tle(expr: BoundExpr, resno: i16, name: &str) -> SetOpTargetEntry {
        SetOpTargetEntry { expr, resno, resname: name.to_string(), ressortgroupref: 0, resjunk: false }
    }

    fn sgc(sortop: Oid, hashable: bool) -> SortGroupClause {
        SortGroupClause { tle_sort_group_ref: 0, eqop: 96, sortop, nulls_first: false, hashable }
    }

    fn leaf_subquery(rtindex: u32, name: &str, ty: TypeId, rows: f64, workers: u32) -> SetOpSubquery {
        let entry = tle(BoundExpr::column(0, rtindex, 1, ty), 1, name);
        let cheapest = SetOpPath {
            kind: SetOpPathKind::LeafPlaceholder { rtindex },
            cost: Cost { startup: 0.0, total: rows },
            rows,
            width: 4.0,
            disabled_nodes: 0,
            pathkeys: Vec::new(),
            parallel_safe: workers > 0,
            parallel_workers: 0,
        };
        let partial_paths = if workers > 0 {
            vec![SetOpPath {
                kind: SetOpPathKind::LeafPlaceholder { rtindex },
                cost: Cost { startup: 0.0, total: rows / f64::from(workers) },
                rows: rows / f64::from(workers),
                width: 4.0,
                disabled_nodes: 0,
                pathkeys: Vec::new(),
                parallel_safe: true,
                parallel_workers: workers,
            }]
        } else {
            Vec::new()
        };
        SetOpSubquery {
            processed_tlist: vec![entry.clone()],
            parse_target_list: vec![entry],
            has_grouping_or_distinct: false,
            consider_parallel: workers > 0,
            has_lateral_refs: false,
            limit_tuples: -1.0,
            setop_pathkeys: vec![1],
            paths: vec![cheapest.clone()],
            partial_paths,
            cheapest_total_path: Some(cheapest),
            estimated_groups: Some(rows),
        }
    }

    fn with_state<T>(f: impl FnOnce(&PlannerState<'_>) -> Result<T>) -> Result<T> {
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
        let st = PlannerState::new(&ctx);
        f(&st)
    }

    #[test]
    fn generate_setop_tlist_hacks_constants_and_relabels_collation() -> Result<()> {
        let input = vec![
            tle(BoundExpr::constant(Datum::Int4(7), TypeId::INT4), 1, "c1"),
            tle(BoundExpr::column(0, 2, 2, TypeId::TEXT).collated(100), 2, "c2"),
        ];
        let refnames = vec![
            tle(BoundExpr::constant(Datum::Int4(0), TypeId::INT4), 1, "left1"),
            tle(BoundExpr::constant(Datum::Int4(0), TypeId::INT4), 2, "left2"),
        ];
        let (out, trivial) = generate_setop_tlist(
            &[TypeId::INT4, TypeId::TEXT],
            &[0, 950],
            5,
            true,
            &input,
            &refnames,
            None,
        )?;
        assert!(!trivial);
        assert!(matches!(out[0].expr.kind, ExprKind::Const(Datum::Int4(7))));
        assert_eq!(out[0].resname, "left1");
        assert_eq!(out[0].ressortgroupref, 1);
        assert_eq!(out[1].expr.collation, 950);
        assert_eq!(out[1].resname, "left2");
        assert_eq!(out[1].ressortgroupref, 2);
        Ok(())
    }

    #[test]
    fn generate_append_tlist_reconciles_typmods() -> Result<()> {
        let t_v10 = TypeId { oid: oids::VARCHAR, typmod: 14 };
        let t_v20 = TypeId { oid: oids::VARCHAR, typmod: 24 };
        let t_base = TypeId { oid: oids::VARCHAR, typmod: -1 };
        let a = vec![tle(BoundExpr::column(0, 1, 1, t_v10), 1, "a")];
        let b = vec![tle(BoundExpr::column(0, 2, 1, t_v20), 1, "b")];
        let out = generate_append_tlist(&[t_base], &[100], &[&a, &b], &a)?;
        assert_eq!(out[0].expr.ty.typmod, -1);
        assert!(matches!(out[0].expr.kind, ExprKind::Column(c) if c.rt_index == 0 && c.attnum == 1));
        let same = generate_append_tlist(&[t_base], &[100], &[&a, &a], &a)?;
        assert_eq!(same[0].expr.ty.typmod, 14);
        Ok(())
    }

    #[test]
    fn plan_union_children_flattens_and_preserves_order() -> Result<()> {
        with_state(|st| {
            let inner = SetOperationStmt {
                op: SetOpKind::Union,
                all: true,
                larg: SetOpTree::Leaf(1),
                rarg: SetOpTree::Leaf(2),
                col_types: vec![TypeId::INT4],
                col_collations: vec![0],
                group_clauses: vec![sgc(97, true)],
            };
            let outer = SetOperationStmt {
                op: SetOpKind::Union,
                all: false,
                larg: SetOpTree::Op(Box::new(inner)),
                rarg: SetOpTree::Leaf(3),
                col_types: vec![TypeId::INT4],
                col_collations: vec![0],
                group_clauses: vec![sgc(97, true)],
            };
            let mut root = SetOpRoot {
                st,
                topop: &outer,
                has_recursion: false,
                wt_param_id: -1,
                tuple_fraction: 0.0,
                has_outer_plan_params: false,
                query_pathkeys: Vec::new(),
                non_recursive_path: None,
                processed_tlist: Vec::new(),
                subqueries: vec![
                    None,
                    Some(leaf_subquery(1, "a", TypeId::INT4, 10.0, 2)),
                    Some(leaf_subquery(2, "b", TypeId::INT4, 20.0, 2)),
                    Some(leaf_subquery(3, "c", TypeId::INT4, 30.0, 2)),
                ],
                plan_leaf: None,
                coerce_expr: None,
                estimate_groups: None,
            };
            let children = plan_union_children(&mut root, &outer, &[tle(BoundExpr::column(0, 1, 1, TypeId::INT4), 1, "a")])?;
            let ids: Vec<u32> = children.iter().filter_map(|c| c.rel.relids.single()).collect();
            assert_eq!(ids, vec![1, 2, 3]);
            Ok(())
        })
    }

    #[test]
    fn intersect_swaps_smaller_input_first_while_except_keeps_order() -> Result<()> {
        with_state(|st| {
            let subs = vec![
                None,
                Some(leaf_subquery(1, "big", TypeId::INT4, 100.0, 0)),
                Some(leaf_subquery(2, "small", TypeId::INT4, 5.0, 0)),
            ];
            let intersect = SetOperationStmt {
                op: SetOpKind::Intersect,
                all: false,
                larg: SetOpTree::Leaf(1),
                rarg: SetOpTree::Leaf(2),
                col_types: vec![TypeId::INT4],
                col_collations: vec![0],
                group_clauses: vec![sgc(97, true)],
            };
            let mut root = SetOpRoot {
                st,
                topop: &intersect,
                has_recursion: false,
                wt_param_id: -1,
                tuple_fraction: 0.0,
                has_outer_plan_params: false,
                query_pathkeys: Vec::new(),
                non_recursive_path: None,
                processed_tlist: Vec::new(),
                subqueries: subs.clone(),
                plan_leaf: None,
                coerce_expr: None,
                estimate_groups: None,
            };
            let rel = plan_set_operations(&mut root)?;
            let best = rel.cheapest_total_path.ok_or_else(|| PgError::internal("no path"))?;
            match best.kind {
                SetOpPathKind::SetOp { cmd, lpath, rpath, .. } => {
                    assert_eq!(cmd, SetOpCmd::Intersect);
                    assert_eq!(lpath.rows, 5.0);
                    assert_eq!(rpath.rows, 100.0);
                }
                other => return Err(PgError::internal(format!("unexpected path: {other:?}"))),
            }

            let except = SetOperationStmt { op: SetOpKind::Except, ..intersect };
            let mut root = SetOpRoot {
                st,
                topop: &except,
                has_recursion: false,
                wt_param_id: -1,
                tuple_fraction: 0.0,
                has_outer_plan_params: false,
                query_pathkeys: Vec::new(),
                non_recursive_path: None,
                processed_tlist: Vec::new(),
                subqueries: subs,
                plan_leaf: None,
                coerce_expr: None,
                estimate_groups: None,
            };
            let rel = plan_set_operations(&mut root)?;
            let best = rel.cheapest_total_path.ok_or_else(|| PgError::internal("no path"))?;
            match best.kind {
                SetOpPathKind::SetOp { cmd, lpath, rpath, .. } => {
                    assert_eq!(cmd, SetOpCmd::Except);
                    assert_eq!(lpath.rows, 100.0);
                    assert_eq!(rpath.rows, 5.0);
                }
                other => return Err(PgError::internal(format!("unexpected path: {other:?}"))),
            }
            Ok(())
        })
    }

    #[test]
    fn parallel_append_workers_matches_pg_leftmost_one_pos() {
        let mk = |w| SetOpPath {
            kind: SetOpPathKind::LeafPlaceholder { rtindex: 1 },
            cost: Cost::default(),
            rows: 10.0,
            width: 4.0,
            disabled_nodes: 0,
            pathkeys: Vec::new(),
            parallel_safe: true,
            parallel_workers: w,
        };
        assert_eq!(parallel_append_workers(&[mk(1), mk(1), mk(1), mk(1)], true, 8), 3);
        assert_eq!(parallel_append_workers(&[mk(2), mk(2), mk(2), mk(2), mk(2), mk(2), mk(2), mk(2)], true, 2), 2);
        assert_eq!(parallel_append_workers(&[mk(1), mk(1), mk(1), mk(1)], false, 8), 1);
    }

    #[test]
    fn recursive_union_requires_hashable_for_distinct() -> Result<()> {
        with_state(|st| {
            let op = SetOperationStmt {
                op: SetOpKind::Union,
                all: false,
                larg: SetOpTree::Leaf(1),
                rarg: SetOpTree::Leaf(2),
                col_types: vec![TypeId::INT4],
                col_collations: vec![0],
                group_clauses: vec![sgc(0, false)],
            };
            let mut root = SetOpRoot {
                st,
                topop: &op,
                has_recursion: true,
                wt_param_id: 0,
                tuple_fraction: 0.0,
                has_outer_plan_params: false,
                query_pathkeys: Vec::new(),
                non_recursive_path: None,
                processed_tlist: Vec::new(),
                subqueries: vec![
                    None,
                    Some(leaf_subquery(1, "a", TypeId::INT4, 1.0, 0)),
                    Some(leaf_subquery(2, "b", TypeId::INT4, 1.0, 0)),
                ],
                plan_leaf: None,
                coerce_expr: None,
                estimate_groups: None,
            };
            let err = plan_set_operations(&mut root).err().ok_or_else(|| PgError::internal("expected error"))?;
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
            Ok(())
        })
    }
}
