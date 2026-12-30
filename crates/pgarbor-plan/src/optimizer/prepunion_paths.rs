//! Recursion, leaf child path construction, union child flattening, and append path builders.

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::TypeId;

use crate::cost::{cpu_operator_cost, cpu_tuple_cost};
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

use super::ops::{generate_nonunion_paths, generate_union_paths};
use super::super::relids::Relids;
use super::{
    add_setop_partial_path, add_setop_path, check_types_hashable, generate_append_tlist,
    generate_setop_grouplist, generate_setop_tlist, grouping_is_hashable,
    pathkeys_count_contained_in, postprocess_setop_rel, same_union_signature, tlist_same_collations,
    tlist_same_datatypes, ChildResult, SetOpKind, SetOpPath, SetOpPathKind, SetOpRel, SetOpRoot,
    SetOpTargetEntry, SetOpTree, SetOperationStmt, APPEND_CPU_COST_MULTIPLIER,
};

/// PG `recurse_set_operations`.
///
/// Recursively handle one step in a tree of set operations.
/// For leaf `RangeTblRef` nodes, plans the subquery without populating `rel.pathlist`
/// (the caller builds `SubqueryScan` paths via `build_setop_child_paths`).
/// For `SetOperationStmt` nodes, builds paths via `generate_union_paths` or `generate_nonunion_paths`,
/// inserting a projection if output types/collations do not match caller requirements.
pub(super) fn recurse_set_operations(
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
pub(super) fn generate_recursion_path(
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

/// PG `build_setop_child_paths`.
///
/// Build `SubqueryScan` paths for a leaf `RTE_SUBQUERY` set-operation child relation,
/// including sorted / incrementally sorted paths when `interesting_pathkeys` is non-empty,
/// and the cheapest partial path when parallel-safe and non-lateral.
pub(super) fn build_setop_child_paths(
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

pub(super) fn make_append_path(subpaths: &[SetOpPath], first_partial_path: usize, parallel_aware: bool, parallel_workers: u32, pathkeys: Vec<u32>) -> SetOpPath {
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

pub(super) fn make_merge_append_path(subpaths: &[SetOpPath], pathkeys: Vec<u32>) -> SetOpPath {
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

/// PG `plan_union_children`.
///
/// Pull up children of a UNION node that are identically-propertied UNIONs (and UNION ALL under UNION),
/// returning planned child results in left-to-right order.
pub(super) fn plan_union_children(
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
