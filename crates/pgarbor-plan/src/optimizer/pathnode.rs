//! Ported from PostgreSQL's `src/backend/optimizer/util/pathnode.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Makes paths, and decides which of them a rel keeps.
use std::cmp::Ordering;
use std::rc::Rc;

use super::pathnodes::{JoinCostWorkspace, JoinPathExtraData, JoinType, Path, PathKey, RelId, RelOptInfo};
use super::relids::Relids;
use crate::scan_cost::Cost;

#[path = "pathnode_create.rs"]
mod create;

/// `CostSelector`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CostSelector {
    Startup,
    Total,
}

/// `PathCostComparison`, `PathKeysComparison`, `BMS_Comparison`: which one is better in the respect that is compared.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Comparison {
    Equal,
    Better1,
    Better2,
    Different,
}

/// `STD_FUZZ_FACTOR`.
const STD_FUZZ_FACTOR: f64 = 1.01;

/// PG `compare_path_costs`.
pub(crate) fn compare_path_costs(path1: &Path, path2: &Path, criterion: CostSelector) -> Ordering {
    let key = |p: &Path| match criterion {
        CostSelector::Startup => (p.cost.startup, p.cost.total),
        CostSelector::Total => (p.cost.total, p.cost.startup),
    };
    let (a, b) = (key(path1), key(path2));
    path1.disabled_nodes.cmp(&path2.disabled_nodes).then(a.0.total_cmp(&b.0)).then(a.1.total_cmp(&b.1))
}

/// PG `compare_fractional_path_costs`.
pub(crate) fn compare_fractional_path_costs(path1: &Path, path2: &Path, fraction: f64) -> Ordering {
    if fraction <= 0.0 || fraction >= 1.0 {
        return compare_path_costs(path1, path2, CostSelector::Total);
    }
    path1.disabled_nodes.cmp(&path2.disabled_nodes).then(path1.cost.part(fraction).total_cmp(&path2.cost.part(fraction)))
}

/// PG `compare_pathkeys`: the longer one is better when one starts with the other.
pub(crate) fn compare_pathkeys(keys1: &[PathKey], keys2: &[PathKey]) -> Comparison {
    let both = keys1.len().min(keys2.len());
    if keys1[..both] != keys2[..both] {
        return Comparison::Different;
    }
    match keys1.len().cmp(&keys2.len()) {
        Ordering::Equal => Comparison::Equal,
        Ordering::Greater => Comparison::Better1,
        Ordering::Less => Comparison::Better2,
    }
}

/// PG `bms_subset_compare`, with `Better1` if `a` is a subset of `b`.
fn compare_outer(a: Relids, b: Relids) -> Comparison {
    match (a.within(b), b.within(a)) {
        (true, true) => Comparison::Equal,
        (true, false) => Comparison::Better1,
        (false, true) => Comparison::Better2,
        (false, false) => Comparison::Different,
    }
}

/// PG `compare_path_costs_fuzzily`.
fn compare_path_costs_fuzzily(parent: &RelOptInfo, path1: &Path, path2: &Path, fuzz_factor: f64) -> Comparison {
    if path1.disabled_nodes != path2.disabled_nodes {
        return if path1.disabled_nodes < path2.disabled_nodes { Comparison::Better1 } else { Comparison::Better2 };
    }
    // `CONSIDER_PATH_STARTUP_COST`.
    let consider_startup = |p: &Path| if p.required_outer.is_empty() { parent.consider_startup } else { parent.consider_param_startup };
    if path1.cost.total > path2.cost.total * fuzz_factor {
        if consider_startup(path1) && path2.cost.startup > path1.cost.startup * fuzz_factor {
            return Comparison::Different;
        }
        return Comparison::Better2;
    }
    if path2.cost.total > path1.cost.total * fuzz_factor {
        if consider_startup(path2) && path1.cost.startup > path2.cost.startup * fuzz_factor {
            return Comparison::Different;
        }
        return Comparison::Better1;
    }
    if path1.cost.startup > path2.cost.startup * fuzz_factor {
        return Comparison::Better2;
    }
    if path2.cost.startup > path1.cost.startup * fuzz_factor {
        return Comparison::Better1;
    }
    Comparison::Equal
}

/// PG `set_cheapest`.
pub(crate) fn set_cheapest(parent_rel: &mut RelOptInfo) {
    let (mut cheapest_startup_path, mut cheapest_total_path): (Option<Rc<Path>>, Option<Rc<Path>>) = (None, None);
    let mut best_param_path: Option<Rc<Path>> = None;
    let mut parameterized_paths: Vec<Rc<Path>> = Vec::new();
    for path in &parent_rel.pathlist {
        if !path.required_outer.is_empty() {
            parameterized_paths.push(Rc::clone(path));
            if cheapest_total_path.is_some() {
                continue;
            }
            let better = best_param_path.as_ref().is_none_or(|best| match compare_outer(path.required_outer, best.required_outer) {
                Comparison::Equal => compare_path_costs(path, best, CostSelector::Total).is_lt(),
                Comparison::Better1 => true,
                _ => false,
            });
            if better {
                best_param_path = Some(Rc::clone(path));
            }
            continue;
        }
        let better = |old: &Option<Rc<Path>>, criterion| {
            old.as_ref().is_none_or(|old| match compare_path_costs(old, path, criterion) {
                Ordering::Greater => true,
                Ordering::Equal => compare_pathkeys(&old.pathkeys, &path.pathkeys) == Comparison::Better2,
                Ordering::Less => false,
            })
        };
        if better(&cheapest_startup_path, CostSelector::Startup) {
            cheapest_startup_path = Some(Rc::clone(path));
        }
        if better(&cheapest_total_path, CostSelector::Total) {
            cheapest_total_path = Some(Rc::clone(path));
        }
    }
    if let Some(path) = &cheapest_total_path {
        parameterized_paths.insert(0, Rc::clone(path));
    }
    parent_rel.cheapest_startup_path = cheapest_startup_path;
    parent_rel.cheapest_total_path = cheapest_total_path.or(best_param_path);
    parent_rel.cheapest_unique_path = None;
    parent_rel.cheapest_parameterized_paths = parameterized_paths;
}

/// The order of a path as far as [`add_path`] goes by it: one that depends on outer rows is not credited with any.
fn compared_pathkeys(path: &Path) -> &[PathKey] {
    if path.required_outer.is_empty() { &path.pathkeys } else { &[] }
}

/// PG `add_path`.
pub(crate) fn add_path(parent_rel: &mut RelOptInfo, new_path: Path) {
    let mut accept_new = true;
    let mut insert_at = 0;
    let mut i = 0;
    while let Some(old_path) = parent_rel.pathlist.get(i).cloned() {
        let mut remove_old = false;
        let costcmp = compare_path_costs_fuzzily(parent_rel, &new_path, &old_path, STD_FUZZ_FACTOR);
        if costcmp != Comparison::Different {
            let keyscmp = compare_pathkeys(compared_pathkeys(&new_path), compared_pathkeys(&old_path));
            if keyscmp != Comparison::Different {
                let outercmp = compare_outer(new_path.required_outer, old_path.required_outer);
                let subset1 = matches!(outercmp, Comparison::Equal | Comparison::Better1);
                let subset2 = matches!(outercmp, Comparison::Equal | Comparison::Better2);
                match costcmp {
                    Comparison::Equal => match keyscmp {
                        Comparison::Better1 => {
                            if subset1 && new_path.rows <= old_path.rows && new_path.parallel_safe >= old_path.parallel_safe {
                                remove_old = true;
                            }
                        }
                        Comparison::Better2 => {
                            if subset2 && new_path.rows >= old_path.rows && new_path.parallel_safe <= old_path.parallel_safe {
                                accept_new = false;
                            }
                        }
                        _ => match outercmp {
                            Comparison::Equal => {
                                if new_path.parallel_safe && !old_path.parallel_safe {
                                    remove_old = true;
                                } else if !new_path.parallel_safe && old_path.parallel_safe {
                                    accept_new = false;
                                } else if new_path.rows < old_path.rows {
                                    remove_old = true;
                                } else if new_path.rows > old_path.rows {
                                    accept_new = false;
                                } else if compare_path_costs_fuzzily(parent_rel, &new_path, &old_path, 1.000_000_000_1) == Comparison::Better1 {
                                    remove_old = true;
                                } else {
                                    accept_new = false;
                                }
                            }
                            Comparison::Better1 => {
                                if new_path.rows <= old_path.rows && new_path.parallel_safe >= old_path.parallel_safe {
                                    remove_old = true;
                                }
                            }
                            Comparison::Better2 => {
                                if new_path.rows >= old_path.rows && new_path.parallel_safe <= old_path.parallel_safe {
                                    accept_new = false;
                                }
                            }
                            Comparison::Different => {}
                        },
                    },
                    Comparison::Better1 => {
                        if keyscmp != Comparison::Better2 && subset1 && new_path.rows <= old_path.rows && new_path.parallel_safe >= old_path.parallel_safe {
                            remove_old = true;
                        }
                    }
                    Comparison::Better2 => {
                        if keyscmp != Comparison::Better1 && subset2 && new_path.rows >= old_path.rows && new_path.parallel_safe <= old_path.parallel_safe {
                            accept_new = false;
                        }
                    }
                    Comparison::Different => {}
                }
            }
        }
        if remove_old {
            parent_rel.pathlist.remove(i);
        } else {
            // The list is sorted by the number of disabled nodes, then by total cost.
            if new_path.disabled_nodes > old_path.disabled_nodes || (new_path.disabled_nodes == old_path.disabled_nodes && new_path.cost.total >= old_path.cost.total) {
                insert_at = i + 1;
            }
            i += 1;
        }
        if !accept_new {
            break;
        }
    }
    if accept_new {
        let at = insert_at.min(parent_rel.pathlist.len());
        parent_rel.pathlist.insert(at, Rc::new(new_path));
    }
}

/// PG `add_path_precheck`: whether a path with at least these costs could still be of use.
pub(crate) fn add_path_precheck(parent_rel: &RelOptInfo, disabled_nodes: u32, cost: Cost, pathkeys: &[PathKey], required_outer: Relids) -> bool {
    let new_path_pathkeys: &[PathKey] = if required_outer.is_empty() { pathkeys } else { &[] };
    let consider_startup = if required_outer.is_empty() { parent_rel.consider_startup } else { parent_rel.consider_param_startup };
    for old_path in &parent_rel.pathlist {
        if old_path.disabled_nodes != disabled_nodes {
            if disabled_nodes < old_path.disabled_nodes {
                break;
            }
        } else if cost.total <= old_path.cost.total * STD_FUZZ_FACTOR {
            break;
        }
        if cost.startup > old_path.cost.startup * STD_FUZZ_FACTOR || !consider_startup {
            let keyscmp = compare_pathkeys(new_path_pathkeys, compared_pathkeys(old_path));
            if matches!(keyscmp, Comparison::Equal | Comparison::Better2) && required_outer == old_path.required_outer {
                return false;
            }
        }
    }
    true
}

/// PG `add_partial_path`.
pub(crate) fn add_partial_path(parent_rel: &mut RelOptInfo, new_path: Path) {
    if !new_path.parallel_safe || !parent_rel.consider_parallel || new_path.parallel_workers == 0 {
        return;
    }
    let mut accept_new = true;
    let mut insert_at = 0;
    let mut i = 0;
    while let Some(old_path) = parent_rel.partial_pathlist.get(i).cloned() {
        let mut remove_old = false;
        let keyscmp = compare_pathkeys(&new_path.pathkeys, &old_path.pathkeys);
        if keyscmp != Comparison::Different {
            if new_path.disabled_nodes != old_path.disabled_nodes {
                if new_path.disabled_nodes > old_path.disabled_nodes {
                    accept_new = false;
                } else {
                    remove_old = true;
                }
            } else if new_path.cost.total > old_path.cost.total * STD_FUZZ_FACTOR {
                if keyscmp != Comparison::Better1 {
                    accept_new = false;
                }
            } else if old_path.cost.total > new_path.cost.total * STD_FUZZ_FACTOR {
                if keyscmp != Comparison::Better2 {
                    remove_old = true;
                }
            } else if keyscmp == Comparison::Better1 {
                remove_old = true;
            } else if keyscmp == Comparison::Better2 {
                accept_new = false;
            } else if old_path.cost.total > new_path.cost.total * 1.000_000_000_1 {
                remove_old = true;
            } else {
                accept_new = false;
            }
        }
        if remove_old {
            parent_rel.partial_pathlist.remove(i);
        } else {
            if new_path.cost.total >= old_path.cost.total {
                insert_at = i + 1;
            }
            i += 1;
        }
        if !accept_new {
            break;
        }
    }
    if accept_new {
        let at = insert_at.min(parent_rel.partial_pathlist.len());
        parent_rel.partial_pathlist.insert(at, Rc::new(new_path));
    }
}

/// PG `add_partial_path_precheck`.
pub(crate) fn add_partial_path_precheck(parent_rel: &RelOptInfo, disabled_nodes: u32, total_cost: f64, pathkeys: &[PathKey]) -> bool {
    for old_path in &parent_rel.partial_pathlist {
        let keyscmp = compare_pathkeys(pathkeys, &old_path.pathkeys);
        if keyscmp != Comparison::Different {
            if total_cost > old_path.cost.total * STD_FUZZ_FACTOR && keyscmp != Comparison::Better1 {
                return false;
            }
            if old_path.cost.total > total_cost * STD_FUZZ_FACTOR && keyscmp != Comparison::Better2 {
                return true;
            }
        }
    }
    add_path_precheck(parent_rel, disabled_nodes, Cost { startup: total_cost, total: total_cost }, pathkeys, Relids::EMPTY)
}

/// PG `calc_nestloop_required_outer`.
pub(crate) fn calc_nestloop_required_outer(outerrelids: Relids, outer_paramrels: Relids, inner_paramrels: Relids) -> Relids {
    if inner_paramrels.is_empty() {
        return outer_paramrels;
    }
    outer_paramrels.or(inner_paramrels).minus(outerrelids)
}

/// PG `calc_non_nestloop_required_outer`.
pub(crate) fn calc_non_nestloop_required_outer(outer_path: &Path, inner_path: &Path) -> Relids {
    outer_path.required_outer.or(inner_path.required_outer)
}

/// Optional inputs to [`PlannerInfo::create_append_path`].
#[derive(Default)]
pub(crate) struct AppendPathSpec {
    pub subpaths: Vec<Rc<Path>>,
    pub partial_subpaths: Vec<Rc<Path>>,
    pub pathkeys: Vec<PathKey>,
    pub required_outer: Relids,
    pub parallel_workers: u32,
    pub parallel_aware: bool,
    pub rows: Option<f64>,
}

/// Shared join metadata for `create_{nestloop,mergejoin,hashjoin}_path`.
pub(crate) struct JoinBuildCtx<'a, 'b> {
    pub joinrel: RelId,
    pub jointype: JoinType,
    pub workspace: &'a JoinCostWorkspace,
    pub extra: &'a JoinPathExtraData<'b>,
    pub outer: &'a Rc<Path>,
    pub inner: &'a Rc<Path>,
    pub required_outer: Relids,
}

/// Key and clause inputs for [`PlannerInfo::create_mergejoin_path`].
pub(crate) struct MergeJoinKeys {
    pub outersortkeys: Vec<PathKey>,
    pub outer_presorted_keys: usize,
    pub innersortkeys: Vec<PathKey>,
    pub pathkeys: Vec<PathKey>,
    pub mergeclauses: Vec<usize>,
}

#[cfg(test)]
#[path = "pathnode_tests.rs"]
mod tests;
