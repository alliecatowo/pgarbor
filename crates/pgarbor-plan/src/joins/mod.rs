//! The planner for a FROM clause: which rows are joined with which first, and how (PG `query_planner`).
//!
//! | step | module |
//! |---|---|
//! | the joins and conditions as lists | [`problem`] |
//! | which expressions are equal, and the conditions that follow | [`classes`] |
//! | the ways to read each range entry | [`base`] |
//! | all orders and methods of joins, by cost | [`search`], [`paths`], [`sizes`] |
//! | the plan nodes of the cheapest one | [`make`] |
mod base;
pub(crate) mod classes;
mod make;
mod paths;
mod problem;
mod relids;
mod search;
mod sizes;

use pgarbor_common::Result;

use crate::context::PlannerState;
use crate::join_size;
use crate::logical::LogicalPlan;
use crate::plan::{PlanNode, SortKeySpec};
use crate::scan_cost::SortSize;
use crate::wanted::{Then, Wanted, Way, Ways};
use problem::is_known;
use search::Search;

/// The plan for `lp`, joins and conditions over scans, whose rows are `wanted` that way. `None` if it has parts that this
/// planner does not know.
pub(crate) fn plan(st: &mut PlannerState, lp: &LogicalPlan, wanted: &Wanted) -> Result<Option<PlanNode>> {
    let mut seen = Vec::new();
    if !is_known(lp, lp.level, &mut seen) || seen.len() < 2 || seen.len() > base::MOST || wanted.then == Then::First {
        return Ok(None);
    }
    let Some((mut p, tree, visible)) = base::problem(st, lp)? else { return Ok(None) };
    p.note_above(lp);
    let groups = p.deconstruct(st, tree)?;
    p.base_equalities(st)?;
    p.settle_entries(st)?;
    let mut keys = Vec::new();
    let mut wanted_keys = Vec::with_capacity(wanted.keys.len());
    for spec in &wanted.keys {
        let expr = p.place(spec.expr.clone(), &visible)?;
        let key = p.key(st, &SortKeySpec { expr, ..spec.clone() }, true)?;
        if let Some(key) = key.filter(|k| !p.is_redundant(k, &keys)) {
            keys.push(key);
        }
        wanted_keys.push(key);
    }
    let mut s = Search::new(p, lp, wanted.share().wants_first_rows());
    s.any_order = matches!(wanted.then, Then::Group(_));
    // An order with an expression that nothing can sort by is no order.
    if wanted_keys.iter().all(Option::is_some) {
        s.keys = keys;
    }
    s.read_entries(st)?;
    let top = s.join_all(st, &groups)?;
    let rel = &s.rels[top];
    let mut ways = Ways::new(s.first_rows);
    for path in rel.paths.iter().filter(|p| p.needs.is_empty()) {
        ways.add(Way { disabled: path.disabled, cost: path.cost, order: order_of(&s, path, wanted, &wanted_keys), way: path.clone() });
    }
    let groups = match &wanted.then {
        Then::Group(_) => {
            let exprs: Vec<_> = wanted.keys.iter().map(|k| k.expr.clone()).collect();
            join_size::groups(st, lp, &exprs, rel.rows)?.0
        }
        _ => 1.0,
    };
    let size = SortSize { rows: rel.rows, width: rel.width, kept: None, memory: st.ctx.options.work_mem };
    let Some(best) = ways.best(wanted, size, groups, !st.ctx.options.enable_sort) else {
        return Err(pgarbor_common::PgError::internal("could not devise a query plan for the given query"));
    };
    let order = order_of(&s, &best, wanted, &wanted_keys);
    let mut node = s.make(st, &best)?;
    node.ordering = order;
    Ok(Some(node))
}

/// The wanted sort keys that `path` gives, in its order.
fn order_of(s: &Search, path: &paths::Path, wanted: &Wanted, keys: &[Option<paths::Key>]) -> Vec<SortKeySpec> {
    let mut out: Vec<SortKeySpec> = Vec::new();
    let mut classes: Vec<usize> = Vec::new();
    let mut given = path.keys.iter();
    let mut left: Vec<(&SortKeySpec, paths::Key)> = Vec::new();
    for (spec, key) in wanted.keys.iter().zip(keys) {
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
