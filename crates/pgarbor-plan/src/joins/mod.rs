//! The planner for a FROM clause: which rows are joined with which first, and how (PG `query_planner`).
//!
//! | step | module |
//! |---|---|
//! | the joins and conditions as lists | [`problem`] |
//! | which expressions are equal, and the conditions that follow | [`classes`] |
//! | the ways to read each range entry | [`base`] |
//! | all orders and methods of joins, by cost | [`search`], [`paths`], [`sizes`] |
//! | the plan nodes of the cheapest one | [`make`] |
//! | values of merged sub-queries, which keep their place | [`computed`] |
mod base;
mod computed;
pub(crate) mod classes;
mod make;
mod paths;
mod problem;
mod relids;
mod search;
mod sizes;

use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::Result;

use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::paths::{Goal, Rel};
use crate::plan::SortKeySpec;
use crate::wanted::Equal;
pub(crate) use problem::is_known;
use search::Search;

/// The paths for `lp`, joins and conditions over scans. `None` if it has parts that this planner does not know, or is one
/// table whose rows are all read in any order, for which [`crate::index::choose_scan`] is enough.
pub(crate) fn paths(st: &mut PlannerState, lp: &LogicalPlan, goal: &Goal, equal: &Rc<Equal>) -> Result<Option<Rel>> {
    let mut seen = Vec::new();
    if !is_known(lp, lp.level, &mut seen) || seen.len() > base::MOST {
        return Ok(None);
    }
    let alone = seen.len() < 2;
    if alone && ((goal.order.is_empty() && !goal.first_rows()) || !is_stored_table(st, lp)) {
        return Ok(None);
    }
    let Some((mut p, tree, visible)) = base::problem(st, lp)? else { return Ok(None) };
    p.note_above(lp);
    let groups = p.deconstruct(st, tree)?;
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
    let mut s = Search::new(p, Rc::new(lp.clone()), goal.first_rows());
    s.any_order = goal.any_sequence;
    // An order with an expression that nothing can sort by is no order.
    if spec_keys.iter().all(Option::is_some) {
        s.keys = keys;
    }
    s.read_entries(st)?;
    s.reduce_unique_semijoins(st)?;
    s.p.shares = Some(Default::default());
    let top = s.join_all(st, &groups)?;
    let (rows, width) = (s.rels[top].rows, s.rels[top].width);
    let found: Vec<Rc<paths::Path>> = s.rels[top].paths.iter().filter(|p| p.needs.is_empty()).cloned().collect();
    let orders: Vec<Vec<SortKeySpec>> = found.iter().map(|path| order_of(&s, path, &specs, &spec_keys)).collect();
    let search = Rc::new(RefCell::new(s));
    let mut rel = Rel::new(goal.first_rows(), Rc::clone(equal));
    for (path, order) in found.into_iter().zip(orders) {
        let (search, chosen) = (Rc::clone(&search), Rc::clone(&path));
        let made = crate::paths::Path::new(st, path.cost, rows, width, move |st| search.borrow_mut().make(st, &chosen));
        rel.add(crate::paths::Path { disabled: path.disabled, order, ..made });
    }
    if rel.paths.is_empty() {
        return Err(pgarbor_common::PgError::internal("could not devise a query plan for the given query"));
    }
    Ok(Some(rel))
}

/// Whether `lp` is a scan of one stored table without members.
fn is_stored_table(st: &PlannerState, lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Filter(f) => is_stored_table(st, &f.input),
        LogicalNode::Scan(scan) => match &scan.source {
            ScanSource::Table { is_virtual: false, .. } => !st.is_inherit_scan(lp.level, scan.rt_index),
            ScanSource::Table { table, .. } => crate::system_index::scans_by_index(scan, table),
            _ => false,
        },
        _ => false,
    }
}

/// The sort keys of `specs`, which are `keys` for the search, that `path` gives, in its order.
fn order_of(s: &Search, path: &paths::Path, specs: &[SortKeySpec], keys: &[Option<paths::Key>]) -> Vec<SortKeySpec> {
    let mut out: Vec<SortKeySpec> = Vec::new();
    let mut classes: Vec<usize> = Vec::new();
    let mut given = path.keys.iter();
    let mut left: Vec<(&SortKeySpec, paths::Key)> = Vec::new();
    for (spec, key) in specs.iter().zip(keys) {
        let Some(key) = key else { return Vec::new() };
        left.push((spec, *key));
    }
    loop {
        // A key that says nothing new is there anyway.
        while let Some(at) = left.iter().position(|(_, k)| s.p.classes.get(k.class).has_const || classes.contains(&k.class)) {
            if at > 0 && !s.any_order {
                break;
            }
            out.push(left.remove(at).0.clone());
        }
        let Some(next) = given.next() else { break };
        let at = left.iter().position(|(_, k)| k.class == next.class);
        let Some(at) = at.filter(|at| s.any_order || *at == 0) else { break };
        let (spec, _) = left.remove(at);
        classes.push(next.class);
        out.push(SortKeySpec { descending: next.descending, nulls_first: next.nulls_first, ..spec.clone() });
    }
    out
}
