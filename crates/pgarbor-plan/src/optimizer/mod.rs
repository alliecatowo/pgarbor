//! The planner for a FROM clause: which rows are joined with which first, and how. It follows PostgreSQL's
//! `src/backend/optimizer` function by function (PostgreSQL License, THIRD_PARTY_NOTICES.md); every module is named after the
//! file that it is ported from.
//!
//! | step | module |
//! |---|---|
//! | the joins and conditions as lists | [`prepjointree`], [`initsplan`], [`analyzejoins`] |
//! | which expressions are equal, and the conditions that follow | [`equivclass`] |
//! | rows and costs | [`clausesel`], [`costsize`] |
//! | the ways to read each range entry, and to read members as one | [`allpaths`], [`indxpath`] |
//! | the order of joins, and joins of partitions | [`joinrels`], [`relnode`] |
//! | the methods of joins | [`joinpath`], [`pathkeys`] |
//! | which paths are worth keeping | [`pathnode`] |
//! | the plan nodes of the chosen one | [`createplan`] |
//! | values of merged sub-queries, which keep their place | [`placeholder`] |
mod allpaths;
mod analyzejoins;
mod clausesel;
mod costsize;
pub(crate) mod createplan;
pub(crate) mod equivclass;
mod indxpath;
mod initsplan;
mod joinpath;
mod joinrels;
pub(crate) mod parallel_append_agg;
pub(crate) mod parallel_fallback;
pub(crate) mod parallel_safety;
mod pathkeys;
mod pathnode;
mod pathnodes;
mod placeholder;
pub(crate) mod planner;
mod prepjointree;
pub(crate) mod prepunion;
pub(crate) mod relids;
pub(crate) mod relnode;

use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::Result;

use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::paths::{Goal, Rel};
use crate::plan::SortKeySpec;
use crate::wanted::Equal;
pub(crate) use initsplan::is_known;
use pathnodes::{PathKey, PlannerInfo};

/// PG `query_planner`: the paths for `lp`, joins and conditions over scans, with those that workers share. `None` if it has
/// parts that this planner does not know, or is one table whose rows are all read in any order, for which
/// [`crate::index::choose_scan`] is enough.
pub(crate) fn paths(st: &mut PlannerState, lp: &LogicalPlan, goal: &Goal, equal: &Rc<Equal>) -> Result<Option<Rel>> {
    if st.in_no_rows {
        return Ok(None);
    }
    let mut seen = Vec::new();
    if !is_known(lp, lp.level, &mut seen) || seen.len() > prepjointree::MOST {
        return Ok(None);
    }
    let alone = seen.len() < 2;
    if alone && ((goal.order.is_empty() && !goal.first_rows() && !st.parallel_mode_ok) || !is_stored_table(st, lp)) {
        return Ok(None);
    }
    let Some((mut p, tree, visible)) = prepjointree::problem(st, lp)? else { return Ok(None) };
    p.note_above(lp);
    let joinlist = p.deconstruct(st, tree)?;
    p.base_equalities(st)?;
    p.note_sources();
    p.settle_entries(st)?;
    let specs = equal.needed(&goal.order);
    let mut keys = Vec::new();
    let mut spec_keys = Vec::with_capacity(specs.len());
    for spec in &specs {
        let expr = p.place(spec.expr.clone(), &visible)?;
        let key = p.key(st, &SortKeySpec { expr, ..spec.clone() }, true)?;
        if let Some(key) = key.filter(|k| !p.is_redundant(k, &keys)) {
            keys.push(key);
        }
        spec_keys.push(key);
    }
    let mut root = PlannerInfo::new(p, Rc::new(lp.clone()), goal);
    root.parallel_mode_ok = st.parallel_mode_ok;
    // An order with an expression that nothing can sort by is no order.
    if spec_keys.iter().all(Option::is_some) {
        root.query_pathkeys = keys;
    }
    root.reduce_unique_semijoins(st)?;
    // PG `make_one_rel`.
    root.add_base_rels_to_query(st)?;
    root.set_base_rel_pathlists(st)?;
    root.p.shares = Some(Default::default());
    let top = root.make_rel_from_joinlist(st, &joinlist)?;
    // PG `apply_scanjoin_target_to_paths`: project paths and partial paths, then generate gather paths.
    let target_width = root.rel(top).width;
    planner::apply_scanjoin_target_to_paths(&mut root, st, top, 0.0, target_width, true, true)?;
    let final_rel = root.rel(top);
    let (rows, width, consider_parallel) = (final_rel.rows, final_rel.width, final_rel.consider_parallel);
    let parallel_ok = root.parallel_mode_ok;
    let pathlist: Vec<Rc<pathnodes::Path>> = final_rel.pathlist.iter().filter(|p| p.required_outer.is_empty()).cloned().collect();
    let partial_pathlist = final_rel.partial_pathlist.clone();
    let of = |path: &Rc<pathnodes::Path>| (Rc::clone(path), order_of(&root, path, &specs, &spec_keys));
    let pathlist: Vec<_> = pathlist.iter().map(of).collect();
    let partial_pathlist: Vec<_> = partial_pathlist.iter().map(of).collect();
    let has_partial = !partial_pathlist.is_empty();
    let root = Rc::new(RefCell::new(root));
    let made = |st: &mut PlannerState, path: Rc<pathnodes::Path>, order: Vec<SortKeySpec>, rows: f64, is_partial: bool| -> Result<crate::paths::Path> {
        let flat = match &path.node {
            pathnodes::PathNode::MergeAppend(a) if !path.parallel_aware && path.required_outer.is_empty() && a.subpaths.len() > 1 => {
                Some((&a.subpaths, a.limit_tuples, true))
            }
            pathnodes::PathNode::Append(a) if !path.parallel_aware && path.required_outer.is_empty() && path.pathkeys.is_empty() && a.subpaths.len() > 1 => {
                Some((&a.subpaths, a.limit_tuples, false))
            }
            _ => None,
        };
        let mut parts = Vec::new();
        let mut prune = None;
        if let Some((subpaths, limit_tuples, sort)) = flat
            && root.borrow().rel(path.parent).is_simple() {
                prune = root.borrow_mut().append_prune(st, &path, subpaths)?.map(|p| Rc::new(*p));
                for subpath in subpaths {
                    let (disabled, cost) = if sort && !pathkeys::pathkeys_contained_in(&path.pathkeys, &subpath.pathkeys) {
                        root.borrow().cost_sort(st, subpath.disabled_nodes, subpath.cost.total, subpath.rows, subpath.width, limit_tuples)
                    } else {
                        (subpath.disabled_nodes, subpath.cost)
                    };
                    let (root_c, parent_c, sub_c) = (Rc::clone(&root), Rc::clone(&path), Rc::clone(subpath));
                    let part = crate::paths::Path::new(st, cost, subpath.rows, width, move |st| {
                        root_c.borrow_mut().create_append_child(st, &parent_c, &sub_c, limit_tuples, sort)
                    });
                    let part_order = if sort { order.clone() } else { Vec::new() };
                    parts.push(Rc::new(crate::paths::Path {
                        disabled,
                        order: part_order,
                        safe: subpath.parallel_safe,
                        workers: subpath.parallel_workers,
                        ..part
                    }));
                }
            }
        let mark_handled = parallel_ok && consider_parallel && has_partial && !is_partial;
        let (root_c, chosen) = (Rc::clone(&root), Rc::clone(&path));
        let made = crate::paths::Path::new(st, path.cost, rows, width, move |st| {
            let mut node = root_c.borrow_mut().create_plan(st, &chosen)?;
            if mark_handled {
                crate::parallel::mark_planner_handled(&mut node);
            }
            Ok(node)
        });
        Ok(crate::paths::Path {
            disabled: path.disabled_nodes,
            order,
            safe: path.parallel_safe,
            workers: path.parallel_workers,
            parts,
            prune,
            ..made
        })
    };
    let mut rel = Rel::new(goal.first_rows(), Rc::clone(equal));
    rel.consider_parallel = consider_parallel;
    for (path, order) in pathlist {
        rel.add(made(st, path, order, rows, false)?);
    }
    for (path, order) in partial_pathlist {
        let rows = path.rows;
        rel.add_partial(made(st, path, order, rows, true)?);
    }
    if rel.paths.is_empty() {
        return Err(pgarbor_common::PgError::internal("could not devise a query plan for the given query"));
    }
    Ok(Some(rel))
}

/// Whether `lp` is a scan of one stored table, which may have members.
fn is_stored_table(st: &PlannerState, lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Filter(f) => is_stored_table(st, &f.input),
        LogicalNode::Scan(scan) => match &scan.source {
            ScanSource::Table { is_virtual: false, .. } => !scan.with_rowid || !st.is_inherit_scan(lp.level, scan.rt_index),
            ScanSource::Table { table, .. } => crate::system_index::scans_by_index(scan, table),
            _ => false,
        },
        _ => false,
    }
}

/// The sort keys of `specs`, which are `keys` for the search, that `path` gives, in its order.
fn order_of(root: &PlannerInfo, path: &pathnodes::Path, specs: &[SortKeySpec], keys: &[Option<PathKey>]) -> Vec<SortKeySpec> {
    let mut out: Vec<SortKeySpec> = Vec::new();
    let mut classes: Vec<usize> = Vec::new();
    let mut given = path.pathkeys.iter();
    let mut left: Vec<(&SortKeySpec, PathKey)> = Vec::new();
    for (spec, key) in specs.iter().zip(keys) {
        let Some(key) = key else { return Vec::new() };
        left.push((spec, *key));
    }
    loop {
        // A key that says nothing new is there anyway.
        while let Some(at) = left.iter().position(|(_, k)| root.p.classes.get(k.class).has_const || classes.contains(&k.class)) {
            if at > 0 && !root.any_sequence {
                break;
            }
            out.push(left.remove(at).0.clone());
        }
        let Some(next) = given.next() else { break };
        let at = left.iter().position(|(_, k)| k.class == next.class);
        let Some(at) = at.filter(|at| root.any_sequence || *at == 0) else { break };
        let (spec, _) = left.remove(at);
        classes.push(next.class);
        out.push(SortKeySpec { descending: next.descending, nulls_first: next.nulls_first, ..spec.clone() });
    }
    out
}
