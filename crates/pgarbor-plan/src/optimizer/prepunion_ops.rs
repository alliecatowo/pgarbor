//! UNION and non-UNION (INTERSECT / EXCEPT) path generators.

use pgarbor_common::{PgError, Result, SqlState};

use crate::cost::{cpu_operator_cost, cpu_tuple_cost};
use crate::plan::SetOpCmd;
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;

use super::paths::{
    build_setop_child_paths, make_append_path, make_merge_append_path, plan_union_children,
    recurse_set_operations,
};
use super::super::relids::Relids;
use super::{
    add_setop_path, generate_append_tlist, generate_setop_grouplist, generate_setop_tlist,
    get_cheapest_path_for_pathkeys, grouping_is_hashable, grouping_is_sortable,
    parallel_append_workers, parallel_divisor, SetOpKind, SetOpPath, SetOpPathKind, SetOpRel,
    SetOpRoot, SetOpStrategy, SetOpTargetEntry, SetOperationStmt, SortGroupClause,
};

/// PG `generate_union_paths`.
///
/// Generate paths for a `UNION` or `UNION ALL` node, including `Append`, parallel `Append` + `Gather`,
/// `HashAgg`, `Sort -> Unique`, and `MergeAppend -> Unique` when all children expose matching pathkeys.
pub(super) fn generate_union_paths(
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

    let gpath = build_union_gather_path(root, partial_paths_valid, &partial_pathlist);

    if !op.all {
        add_union_distinct_paths(
            root,
            &mut result_rel,
            UnionDistinctCtx {
                apath: &apath,
                gpath: gpath.as_ref(),
                ordered_pathlist: &ordered_pathlist,
                tlist: &tlist,
                group_list: &group_list,
                union_pathkeys: &union_pathkeys,
                try_sorted,
            },
        );
    } else {
        add_setop_path(&mut result_rel, apath);
        if let Some(gp) = gpath {
            add_setop_path(&mut result_rel, gp);
        }
    }

    Ok((result_rel, tlist))
}

fn build_union_gather_path(
    root: &SetOpRoot<'_, '_>,
    partial_paths_valid: bool,
    partial_pathlist: &[SetOpPath],
) -> Option<SetOpPath> {
    let parallel_opts = &root.st.ctx.options.parallel;
    if partial_paths_valid && !partial_pathlist.is_empty() && parallel_opts.workers_per_gather > 0 {
        let workers = parallel_append_workers(partial_pathlist, parallel_opts.append, parallel_opts.workers_per_gather);
        if workers > 0 {
            let div = parallel_divisor(parallel_opts.leader_participation, workers);
            let mut papath = make_append_path(partial_pathlist, 0, parallel_opts.append, workers, Vec::new());
            if parallel_opts.append {
                let mut rows = 0.0;
                for sub in partial_pathlist {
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
    }
}

struct UnionDistinctCtx<'a> {
    apath: &'a SetOpPath,
    gpath: Option<&'a SetOpPath>,
    ordered_pathlist: &'a [SetOpPath],
    tlist: &'a [SetOpTargetEntry],
    group_list: &'a [SortGroupClause],
    union_pathkeys: &'a [u32],
    try_sorted: bool,
}

fn add_union_distinct_paths(
    root: &SetOpRoot<'_, '_>,
    result_rel: &mut SetOpRel,
    ctx: UnionDistinctCtx<'_>,
) {
    let UnionDistinctCtx {
        apath,
        gpath,
        ordered_pathlist,
        tlist,
        group_list,
        union_pathkeys,
        try_sorted,
    } = ctx;
    let d_num_groups = apath.rows;
    let can_sort = grouping_is_sortable(group_list);
    let can_hash = grouping_is_hashable(group_list);
    let hash_disabled = u32::from(!root.st.ctx.options.enable_hashagg);
    let sort_disabled = u32::from(!root.st.ctx.options.enable_sort);
    let n_cols = tlist.len();

    if can_hash {
        add_setop_path(
            result_rel,
            SetOpPath {
                kind: SetOpPathKind::AggHashed {
                    subpath: Box::new(apath.clone()),
                    group_list: group_list.to_vec(),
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
        if let Some(gp) = gpath {
            add_setop_path(
                result_rel,
                SetOpPath {
                    kind: SetOpPathKind::AggHashed {
                        subpath: Box::new(gp.clone()),
                        group_list: group_list.to_vec(),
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
                    pathkeys: union_pathkeys.to_vec(),
                    limit_tuples: -1.0,
                },
                cost: Cost {
                    startup: path.cost.total + cpu_operator_cost() * path.rows * path.rows.max(2.0).log2(),
                    total: path.cost.total + cpu_operator_cost() * path.rows * path.rows.max(2.0).log2() + cpu_tuple_cost() * path.rows,
                },
                rows: path.rows,
                width: path.width,
                disabled_nodes: path.disabled_nodes + sort_disabled,
                pathkeys: union_pathkeys.to_vec(),
                parallel_safe: path.parallel_safe,
                parallel_workers: 0,
            };
        }
        let nkeys = path.pathkeys.len();
        add_setop_path(
            result_rel,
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

        if let Some(gp) = gpath {
            let sp = SetOpPath {
                kind: SetOpPathKind::Sort {
                    subpath: Box::new(gp.clone()),
                    pathkeys: union_pathkeys.to_vec(),
                    limit_tuples: -1.0,
                },
                cost: Cost {
                    startup: gp.cost.total + cpu_operator_cost() * gp.rows * gp.rows.max(2.0).log2(),
                    total: gp.cost.total + cpu_operator_cost() * gp.rows * gp.rows.max(2.0).log2() + cpu_tuple_cost() * gp.rows,
                },
                rows: gp.rows,
                width: gp.width,
                disabled_nodes: gp.disabled_nodes + sort_disabled,
                pathkeys: union_pathkeys.to_vec(),
                parallel_safe: false,
                parallel_workers: 0,
            };
            let nkeys = sp.pathkeys.len();
            add_setop_path(
                result_rel,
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
        let mapath = make_merge_append_path(ordered_pathlist, union_pathkeys.to_vec());
        add_setop_path(
            result_rel,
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
}

/// PG `generate_nonunion_paths`.
///
/// Generate paths for an `INTERSECT`, `INTERSECT ALL`, `EXCEPT`, or `EXCEPT ALL` node.
pub(super) fn generate_nonunion_paths(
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
