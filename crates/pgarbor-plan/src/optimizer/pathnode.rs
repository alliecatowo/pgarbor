//! Ported from PostgreSQL's `src/backend/optimizer/util/pathnode.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Makes paths, and decides which of them a rel keeps.
use std::cmp::Ordering;
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::BoundExpr;

use super::initsplan::UniqueBy;
use super::pathkeys::pathkeys_contained_in;
use super::pathnodes::{
    AppendPath, GatherPath, HashPath, JoinCostWorkspace, JoinPath, JoinPathExtraData, JoinType, MemoizePath, MergeAppendPath, MergePath, Path, PathKey, PathNode,
    PlannerInfo, RelId, RelOptInfo, SortPath, UniqueMethod, UniquePath,
};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::scan_cost::{Cost, SortSize};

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

impl PlannerInfo {
    /// A path of `rel` with the costs and rows of nothing, to be filled in.
    pub(crate) fn blank_path(&self, rel: RelId, node: PathNode) -> Path {
        let r = &self.rels[rel];
        Path {
            node,
            parent: rel,
            relids: r.relids,
            required_outer: Relids::EMPTY,
            ppi_clauses: Vec::new(),
            parallel_aware: false,
            parallel_safe: r.consider_parallel,
            parallel_workers: 0,
            rows: r.rows,
            width: r.width,
            disabled_nodes: 0,
            cost: Cost::default(),
            rescan: Cost::default(),
            pathkeys: Vec::new(),
        }
    }

    /// An `AppendPath` without inputs (PG `create_append_path` in `mark_dummy_rel`).
    pub(crate) fn create_dummy_path(&self, rel: RelId, required_outer: Relids) -> Path {
        Path { rows: 0.0, required_outer, ..self.blank_path(rel, PathNode::Dummy) }
    }

    /// PG `create_append_path`. Without `rows`, those that the inputs give.
    pub(crate) fn create_append_path(&mut self, st: &PlannerState, rel: RelId, spec: AppendPathSpec) -> Path {
        let AppendPathSpec { mut subpaths, mut partial_subpaths, pathkeys, required_outer, parallel_workers, parallel_aware, rows } = spec;
        if parallel_aware {
            // The dearest ones first, so that the workers do not wait for one of them at the end.
            subpaths.sort_by(|a, b| compare_path_costs(b, a, CostSelector::Total));
            partial_subpaths.sort_by(|a, b| compare_path_costs(b, a, CostSelector::Startup));
        }
        let first_partial_path = subpaths.len();
        subpaths.append(&mut partial_subpaths);
        let full_order = pathkeys.is_empty() || (!self.any_sequence && pathkeys_contained_in(&self.query_pathkeys, &pathkeys));
        let limit_tuples = if self.rels[rel].relids == self.all_query_rels && full_order { self.limit_tuples } else { -1.0 };
        let parallel_safe = self.rels[rel].consider_parallel && subpaths.iter().all(|p| p.parallel_safe);
        let ppi_clauses = subpaths.first().filter(|_| !required_outer.is_empty()).map(|p| p.ppi_clauses.clone()).unwrap_or_default();
        let node = PathNode::Append(AppendPath { subpaths, first_partial_path, limit_tuples });
        let mut path = Path { required_outer, ppi_clauses, parallel_aware, parallel_safe, parallel_workers, pathkeys, ..self.blank_path(rel, node) };
        let only = match &path.node {
            PathNode::Append(a) if a.subpaths.len() == 1 => a.subpaths.first().cloned(),
            _ => None,
        };
        match only {
            Some(child) => {
                if child.parallel_aware == parallel_aware {
                    (path.rows, path.disabled_nodes, path.cost) = (child.rows, child.disabled_nodes, child.cost);
                } else {
                    self.cost_append(st, &mut path);
                }
                path.pathkeys.clone_from(&child.pathkeys);
            }
            None => self.cost_append(st, &mut path),
        }
        if let Some(rows) = rows {
            path.rows = rows;
        }
        path.rescan = path.cost;
        path
    }

    /// PG `create_merge_append_path`.
    pub(crate) fn create_merge_append_path(&mut self, st: &PlannerState, rel: RelId, subpaths: Vec<Rc<Path>>, pathkeys: Vec<PathKey>) -> Path {
        let full_order = !self.any_sequence && pathkeys_contained_in(&self.query_pathkeys, &pathkeys);
        let limit_tuples = if self.rels[rel].relids == self.all_query_rels && full_order { self.limit_tuples } else { -1.0 };
        let parallel_safe = self.rels[rel].consider_parallel && subpaths.iter().all(|p| p.parallel_safe);
        let (mut rows, mut disabled_nodes, mut input) = (0.0, 0, Cost::default());
        for subpath in &subpaths {
            rows += subpath.rows;
            let (disabled, cost) = if subpath.pathkeys.starts_with(&pathkeys) {
                (subpath.disabled_nodes, subpath.cost)
            } else {
                self.cost_sort(st, subpath.disabled_nodes, subpath.cost.total, subpath.rows, subpath.width, limit_tuples)
            };
            disabled_nodes += disabled;
            input.startup += cost.startup;
            input.total += cost.total;
        }
        let cost = match subpaths.as_slice() {
            [only] if !only.parallel_aware => input,
            _ => self.cost_merge_append(subpaths.len(), input, rows),
        };
        let node = PathNode::MergeAppend(MergeAppendPath { subpaths, limit_tuples });
        Path { parallel_safe, pathkeys, rows, disabled_nodes, cost, rescan: cost, ..self.blank_path(rel, node) }
    }

    /// PG `create_material_path`.
    pub(crate) fn create_material_path(&self, st: &PlannerState, subpath: &Rc<Path>) -> Path {
        let (cost, rescan) = self.cost_material(st, subpath);
        let disabled_nodes = subpath.disabled_nodes + u32::from(!st.ctx.options.enable_material);
        let parallel_safe = self.rels[subpath.parent].consider_parallel && subpath.parallel_safe;
        Path { node: PathNode::Material(Rc::clone(subpath)), parallel_aware: false, parallel_safe, cost, rescan, disabled_nodes, ..subpath.as_ref().clone() }
    }

    /// PG `create_memoize_path`.
    pub(crate) fn create_memoize_path(&self, st: &PlannerState, subpath: &Rc<Path>, param_exprs: Vec<BoundExpr>, binary_mode: bool, calls: f64) -> Result<Path> {
        let cost = Cost { startup: subpath.cost.startup + crate::cost::cpu_tuple_cost(), total: subpath.cost.total + crate::cost::cpu_tuple_cost() };
        let rescan = self.cost_memoize_rescan(st, subpath, &param_exprs, calls)?;
        let parallel_safe = self.rels[subpath.parent].consider_parallel && subpath.parallel_safe;
        let node = PathNode::Memoize(MemoizePath { subpath: Rc::clone(subpath), param_exprs, binary_mode });
        Ok(Path { node, parallel_aware: false, parallel_safe, cost, rescan, ..subpath.as_ref().clone() })
    }

    /// PG `create_unique_path`: the right side of semijoin `special` with each of its rows once.
    pub(crate) fn create_unique_path(&mut self, st: &PlannerState, rel: RelId, special: usize) -> Result<Option<Rc<Path>>> {
        if let Some(known) = &self.rels[rel].cheapest_unique_path {
            return Ok(known.clone());
        }
        let before = self.enter(rel);
        let found = self.make_unique_path(st, rel, special);
        self.leave(before);
        let found = found?.map(Rc::new);
        self.rels[rel].cheapest_unique_path = Some(found.clone());
        Ok(found)
    }

    fn make_unique_path(&mut self, st: &PlannerState, rel: RelId, special: usize) -> Result<Option<Path>> {
        let (Some(mut by), Some(subpath)) = (self.p.specials[special].unique.clone(), self.rels[rel].cheapest_total_path.clone()) else { return Ok(None) };
        if !subpath.required_outer.is_empty() || subpath.is_dummy() {
            return Ok(None);
        }
        by.hashes &= st.ctx.options.enable_hashagg;
        if !by.sorts && !by.hashes {
            return Ok(None);
        }
        // What is equal to another one, or to a constant, does not count.
        let mut classes: Vec<usize> = Vec::new();
        let (mut exprs, mut ops) = (Vec::new(), Vec::new());
        for (e, op) in by.exprs.clone().iter().zip(&by.ops.clone()) {
            if let Some(facts) = self.p.ops.facts(st, *op).filter(|f| !f.families.is_empty()) {
                let collation = super::createplan::collation_of(e);
                let class = self.p.class_of(e, facts.right, &facts.families, collation);
                if self.p.classes.get(class).has_const || classes.contains(&class) {
                    by.same.push(e.clone());
                    continue;
                }
                classes.push(class);
            }
            exprs.push(e.clone());
            ops.push(*op);
        }
        if exprs.is_empty() {
            return Ok(None);
        }
        (by.exprs, by.ops) = (exprs, ops);
        // A condition above may have been made for any other member of a key's class. Those of this side are equal to
        // the key in every row, so they stay in the output.
        let side = self.rels[rel].relids;
        let side = side.minus(self.p.not_passed_on(side));
        for class in classes {
            for m in &self.p.classes.get(class).members {
                if !m.constant && !m.relids.is_empty() && m.relids.within(side) && !by.exprs.contains(&m.expr) && !by.same.contains(&m.expr) {
                    by.same.push(m.expr.clone());
                }
            }
        }
        let mut plain = Vec::with_capacity(by.exprs.len());
        for (e, op) in by.exprs.iter().zip(&by.ops) {
            plain.push((self.p.plain(e)?, crate::join::equality_families(st, *op)));
        }
        let r = &self.rels[rel];
        let (rel_rows, entry) = (r.rows, r.relids.single().filter(|_| r.child.is_none()).and_then(|id| self.p.entry(id)));
        let with = |by: UniqueBy, umethod: UniqueMethod| {
            let node = PathNode::Unique(UniquePath { subpath: Rc::clone(&subpath), umethod, by });
            let parallel_safe = r.consider_parallel && subpath.parallel_safe;
            Path { parallel_safe, parallel_workers: subpath.parallel_workers, width: subpath.width, disabled_nodes: subpath.disabled_nodes, ..self.blank_path(rel, node) }
        };
        if entry.is_some_and(|e| crate::join::is_unique_by(st, &e.plan, &plain)) {
            let path = with(by, UniqueMethod::Noop);
            return Ok(Some(Path { rows: rel_rows, cost: subpath.cost, rescan: subpath.cost, pathkeys: subpath.pathkeys.clone(), ..path }));
        }
        let keys: Vec<BoundExpr> = plain.into_iter().map(|(e, _)| e).collect();
        let (rows, _) = self.estimate_num_groups(st, &keys, rel_rows)?;
        let num_cols = by.exprs.len();
        let sorted = by.sorts.then(|| {
            let size = SortSize { rows: rel_rows, width: subpath.width, kept: None, memory: st.ctx.options.work_mem };
            let mut cost = subpath.cost.sorted(size);
            cost.total += cpu_operator_cost() * rel_rows * num_cols as f64;
            (u32::from(!st.ctx.options.enable_sort), cost)
        });
        let fits = (subpath.width + 64.0) * rows <= st.ctx.options.hash_mem;
        let hashed = (by.hashes && fits).then(|| (0, subpath.cost.hashed(rel_rows, rows, num_cols, 0.0)));
        let (umethod, (disabled, cost)) = match (sorted, hashed) {
            (Some(s), Some(h)) if h.0 < s.0 || (h.0 == s.0 && h.1.total < s.1.total) => (UniqueMethod::Hash, h),
            (Some(s), _) => (UniqueMethod::Sort, s),
            (None, Some(h)) => (UniqueMethod::Hash, h),
            (None, None) => return Ok(None),
        };
        let path = with(by, umethod);
        Ok(Some(Path { rows, cost, rescan: cost, disabled_nodes: path.disabled_nodes + disabled, ..path }))
    }

    /// PG `create_gather_merge_path`.
    pub(crate) fn create_gather_merge_path(&self, st: &PlannerState, rel: RelId, subpath: &Rc<Path>, rows: Option<f64>) -> Path {
        let rows = rows.unwrap_or(self.rels[rel].rows);
        let num_workers = subpath.parallel_workers;
        let (disabled, cost) = self.cost_gather_merge(st, num_workers, rows, subpath);
        let node = PathNode::GatherMerge(GatherPath { subpath: Rc::clone(subpath), num_workers, single_copy: false });
        let blank = self.blank_path(rel, node);
        Path { parallel_safe: false, rows, cost, rescan: cost, disabled_nodes: disabled, pathkeys: subpath.pathkeys.clone(), ..blank }
    }

    /// PG `create_gather_path`.
    pub(crate) fn create_gather_path(&self, st: &PlannerState, rel: RelId, subpath: &Rc<Path>, rows: Option<f64>) -> Path {
        let rows = rows.unwrap_or(self.rels[rel].rows);
        let single_copy = subpath.parallel_workers == 0;
        let num_workers = subpath.parallel_workers.max(1);
        let pathkeys = if single_copy { subpath.pathkeys.clone() } else { Vec::new() };
        let cost = self.cost_gather(st, rows, subpath);
        let node = PathNode::Gather(GatherPath { subpath: Rc::clone(subpath), num_workers, single_copy });
        let blank = self.blank_path(rel, node);
        Path { parallel_safe: false, rows, cost, rescan: cost, disabled_nodes: subpath.disabled_nodes, pathkeys, ..blank }
    }

    /// PG `create_sort_path`.
    pub(crate) fn create_sort_path(&self, st: &PlannerState, subpath: &Rc<Path>, pathkeys: Vec<PathKey>, limit_tuples: f64) -> Path {
        let (disabled_nodes, cost) = self.cost_sort(st, subpath.disabled_nodes, subpath.cost.total, subpath.rows, subpath.width, limit_tuples);
        let rescan = Cost { startup: 0.0, total: cpu_operator_cost() * subpath.rows };
        let node = PathNode::Sort(SortPath { subpath: Rc::clone(subpath), presorted: 0 });
        Path { node, parallel_aware: false, disabled_nodes, cost, rescan, pathkeys, ..subpath.as_ref().clone() }
    }

    /// PG `create_incremental_sort_path`.
    pub(crate) fn create_incremental_sort_path(&self, st: &PlannerState, subpath: &Rc<Path>, pathkeys: Vec<PathKey>, presorted: usize, limit_tuples: f64) -> Result<Path> {
        let cost = self.cost_incremental_sort(st, &pathkeys, presorted, subpath, limit_tuples)?;
        let node = PathNode::IncrementalSort(SortPath { subpath: Rc::clone(subpath), presorted });
        Ok(Path { node, parallel_aware: false, cost, rescan: cost, pathkeys, ..subpath.as_ref().clone() })
    }

    /// What the three kinds of joins have in common.
    fn join_path(&self, joinrel: RelId, node: PathNode, required_outer: Relids, pathkeys: Vec<PathKey>) -> Path {
        let blank = self.blank_path(joinrel, node);
        let (safe, workers) = blank.join().map_or((false, 0), |j| (j.outer.parallel_safe && j.inner.parallel_safe, j.outer.parallel_workers));
        Path { required_outer, pathkeys, parallel_safe: blank.parallel_safe && safe, parallel_workers: workers, ..blank }
    }

    /// PG `create_nestloop_path`.
    pub(crate) fn create_nestloop_path(&mut self, st: &PlannerState, ctx: JoinBuildCtx<'_, '_>, pathkeys: Vec<PathKey>) -> Result<Path> {
        let JoinBuildCtx { joinrel, jointype, workspace, extra, outer, inner, required_outer } = ctx;
        let mut restrict_clauses = extra.restrictlist.to_vec();
        if inner.required_outer.meets(outer.relids) {
            // PG 18.7 `create_nestloop_path` (`pathnode.c:2706`) / `get_param_path_clause_serials`
            // (`relnode.c:1933`): drop only clauses whose serial is enforced inside `inner`.
            let enforced = self.param_path_clause_serials(inner);
            restrict_clauses.retain(|c| !enforced.contains(&self.p.clauses[*c].serial));
        }
        let info = super::relnode::JoinParamInfo { joinrel, outer_path: outer, inner_path: inner, sjinfo: extra.sjinfo, required_outer, restrict_clauses };
        let (joinrestrictinfo, rows) = self.get_joinrel_parampathinfo(st, info)?;
        let node = PathNode::NestLoop(JoinPath { jointype, inner_unique: extra.inner_unique, outer: Rc::clone(outer), inner: Rc::clone(inner), joinrestrictinfo });
        let mut path = self.join_path(joinrel, node, required_outer, pathkeys);
        path.rows = rows;
        self.final_cost_nestloop(st, &mut path, workspace, extra);
        path.rescan = path.cost;
        Ok(path)
    }

    /// PG `create_mergejoin_path`.
    pub(crate) fn create_mergejoin_path(&mut self, st: &PlannerState, ctx: JoinBuildCtx<'_, '_>, keys: MergeJoinKeys) -> Result<Path> {
        let JoinBuildCtx { joinrel, jointype, workspace, extra, outer, inner, required_outer } = ctx;
        let MergeJoinKeys { outersortkeys, outer_presorted_keys, innersortkeys, pathkeys, mergeclauses } = keys;
        let info = super::relnode::JoinParamInfo { joinrel, outer_path: outer, inner_path: inner, sjinfo: extra.sjinfo, required_outer, restrict_clauses: extra.restrictlist.to_vec() };
        let (joinrestrictinfo, rows) = self.get_joinrel_parampathinfo(st, info)?;
        let join = JoinPath { jointype, inner_unique: extra.inner_unique, outer: Rc::clone(outer), inner: Rc::clone(inner), joinrestrictinfo };
        let node = PathNode::MergeJoin(MergePath { join, mergeclauses, outersortkeys, innersortkeys, outer_presorted_keys, skip_mark_restore: false, materialize_inner: false });
        let mut path = self.join_path(joinrel, node, required_outer, pathkeys);
        path.rows = rows;
        self.final_cost_mergejoin(st, &mut path, workspace, extra)?;
        path.rescan = path.cost;
        Ok(path)
    }

    /// PG 18.7 `get_param_path_clause_serials` (`relnode.c:1933`): serial numbers of all
    /// pushed-down clauses enforced inside `path`.
    pub(crate) fn param_path_clause_serials(&self, path: &Path) -> Vec<usize> {
        if path.required_outer.is_empty() {
            return Vec::new();
        }
        let push_unique = |out: &mut Vec<usize>, serial: usize| {
            if !out.contains(&serial) {
                out.push(serial);
            }
        };
        match &path.node {
            PathNode::NestLoop(j)
            | PathNode::MergeJoin(MergePath { join: j, .. })
            | PathNode::HashJoin(HashPath { join: j, .. }) => {
                let mut out = self.param_path_clause_serials(&j.outer);
                for s in self.param_path_clause_serials(&j.inner) {
                    push_unique(&mut out, s);
                }
                for c in &j.joinrestrictinfo {
                    push_unique(&mut out, self.p.clauses[*c].serial);
                }
                out
            }
            PathNode::Append(a) => Self::intersect_serials(&a.subpaths, |s| self.param_path_clause_serials(s)),
            PathNode::MergeAppend(a) => Self::intersect_serials(&a.subpaths, |s| self.param_path_clause_serials(s)),
            PathNode::Material(sub)
            | PathNode::Memoize(MemoizePath { subpath: sub, .. })
            | PathNode::Sort(SortPath { subpath: sub, .. })
            | PathNode::IncrementalSort(SortPath { subpath: sub, .. })
            | PathNode::Unique(UniquePath { subpath: sub, .. })
            | PathNode::Gather(GatherPath { subpath: sub, .. })
            | PathNode::GatherMerge(GatherPath { subpath: sub, .. }) => self.param_path_clause_serials(sub),
            _ => path.ppi_clauses.iter().map(|c| self.p.clauses[*c].serial).collect(),
        }
    }

    fn intersect_serials(subpaths: &[Rc<Path>], get: impl Fn(&Path) -> Vec<usize>) -> Vec<usize> {
        let Some((first, rest)) = subpaths.split_first() else { return Vec::new() };
        let mut out = get(first);
        for sub in rest {
            if out.is_empty() {
                break;
            }
            let cur = get(sub);
            out.retain(|s| cur.contains(s));
        }
        out
    }

    /// PG `create_hashjoin_path`.
    pub(crate) fn create_hashjoin_path(&mut self, st: &PlannerState, ctx: JoinBuildCtx<'_, '_>, parallel_hash: bool, hashclauses: Vec<usize>) -> Result<Path> {
        let JoinBuildCtx { joinrel, jointype, workspace, extra, outer, inner, required_outer } = ctx;
        let info = super::relnode::JoinParamInfo { joinrel, outer_path: outer, inner_path: inner, sjinfo: extra.sjinfo, required_outer, restrict_clauses: extra.restrictlist.to_vec() };
        let (joinrestrictinfo, rows) = self.get_joinrel_parampathinfo(st, info)?;
        let join = JoinPath { jointype, inner_unique: extra.inner_unique, outer: Rc::clone(outer), inner: Rc::clone(inner), joinrestrictinfo };
        let node = PathNode::HashJoin(HashPath { join, hashclauses });
        let mut path = self.join_path(joinrel, node, required_outer, Vec::new());
        path.parallel_aware = self.rels[joinrel].consider_parallel && parallel_hash;
        path.rows = rows;
        self.final_cost_hashjoin(st, &mut path, workspace, extra)?;
        path.rescan = if workspace.numbatches <= 1.0 { Cost { startup: 0.0, total: path.cost.total - path.cost.startup } } else { path.cost };
        Ok(path)
    }
}

#[cfg(test)]
#[path = "pathnode_tests.rs"]
mod tests;
