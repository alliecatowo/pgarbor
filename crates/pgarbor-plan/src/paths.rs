//! Ways to get the rows of one part of a query, with what they cost, and which of them are worth keeping (PG `Path`,
//! `RelOptInfo`, `add_path`, `get_cheapest_fractional_path`). See `contracts/amendments/pgarbor-plan-paths.md`.
//!
//! A [`Path`] does not have a plan node. It has all that the choice between paths depends on, and a function that builds the
//! node once the path is chosen ([`Path::build`]). Expressions that hold sub-selects are planned by that function, so
//! nothing is planned for a path that loses.
//!
//! The modules that make paths:
//!
//! | rows of | module | PG |
//! |---|---|---|
//! | a FROM clause | [`crate::optimizer`] | `query_planner` |
//! | the steps above it | [`crate::upper`] | `grouping_planner` |
//! | set operations | [`crate::setop`] | `plan_set_operations` |
use std::cmp::Ordering;
use std::rc::Rc;

use pgarbor_common::{PgError, Result};

use crate::context::PlannerState;
use crate::partprune::PruneTree;
use crate::plan::{Estimate, PlanNode, SortKeySpec};
use crate::scan_cost::{Cost, SortSize, FUZZ};
use crate::wanted::Equal;

pub(crate) type Make = Rc<dyn Fn(&mut PlannerState<'_>) -> Result<PlanNode>>;

/// One way to get the rows.
#[derive(Clone)]
pub(crate) struct Path {
    /// Nodes in it that are switched off (PG `disabled_nodes`).
    pub disabled: u32,
    pub cost: Cost,
    pub rows: f64,
    pub width: f64,
    /// The order its rows have, as far as it is of use (PG `pathkeys`). Two orders are compared by [`Equal::presorted`],
    /// which knows what expressions are equal in these rows.
    pub order: Vec<SortKeySpec>,
    /// The query level its node belongs to.
    pub level: u32,
    /// The inputs of an `Append`, each with the columns of the whole: a node of the same kind above it takes these instead.
    pub parts: Vec<Rc<Path>>,
    /// The run-time pruning of `parts`, whose children it counts.
    pub prune: Option<Rc<PruneTree>>,
    /// It can run in a parallel worker as a whole (PG `parallel_safe`).
    pub safe: bool,
    /// Of a partial path, whose rows are the share of one participant: the workers it is for (PG `parallel_workers`).
    pub workers: u32,
    /// Builds the node, see [`Path::build`].
    pub make: Make,
}

impl std::fmt::Debug for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Path").field("disabled", &self.disabled).field("cost", &self.cost).field("rows", &self.rows).field("order", &self.order).finish_non_exhaustive()
    }
}

impl Path {
    pub fn new(st: &PlannerState<'_>, cost: Cost, rows: f64, width: f64, make: impl Fn(&mut PlannerState<'_>) -> Result<PlanNode> + 'static) -> Path {
        Path { disabled: 0, cost, rows, width, order: Vec::new(), level: st.cur_level, parts: Vec::new(), prune: None, safe: false, workers: 0, make: Rc::new(make) }
    }

    /// The only way there is: its node is made already.
    pub fn of_node(st: &PlannerState<'_>, node: PlanNode) -> Path {
        let Estimate { startup_cost, total_cost, rows, width } = node.est;
        let order = node.ordering.clone();
        let disabled = crate::join::disabled(st, &node);
        let safe = st.parallel_mode_ok && crate::parallel::is_node_safe(st, &node);
        let path = Path::new(st, Cost { startup: startup_cost, total: total_cost }, rows, f64::from(width), move |st| {
            st.below = Default::default();
            Ok(node.clone())
        });
        Path { disabled, order, safe, ..path }
    }

    /// A step above `self` that reads all of its rows, with the same order.
    pub fn above(&self, st: &PlannerState<'_>, cost: Cost, make: impl Fn(&mut PlannerState<'_>, PlanNode) -> Result<PlanNode> + 'static) -> Path {
        let below = self.clone();
        Path {
            disabled: self.disabled,
            order: self.order.clone(),
            safe: self.safe,
            workers: self.workers,
            ..Path::new(st, cost, self.rows, self.width, move |st| {
                let input = below.build(st)?;
                make(st, input)
            })
        }
    }

    /// The plan node, with the costs of the path.
    pub fn build(&self, st: &mut PlannerState<'_>) -> Result<PlanNode> {
        pgarbor_common::stack::check()?;
        let mut node = crate::planner::at_level(st, self.level, |st| (self.make)(st))?;
        node.est = Estimate { startup_cost: self.cost.startup, total_cost: self.cost.total, rows: self.rows, width: self.width as u32 };
        node.ordering.clone_from(&self.order);
        Ok(node)
    }

    /// PG `compare_path_costs`.
    fn compare(&self, other: &Path, by_startup: bool) -> Ordering {
        let key = |p: &Path| if by_startup { (p.cost.startup, p.cost.total) } else { (p.cost.total, p.cost.startup) };
        let (a, b) = (key(self), key(other));
        self.disabled.cmp(&other.disabled).then(a.0.total_cmp(&b.0)).then(a.1.total_cmp(&b.1))
    }

    /// PG `compare_fractional_path_costs`: which one is the better one to read only the part `fraction` of.
    fn compare_part(&self, other: &Path, fraction: f64) -> Ordering {
        if fraction <= 0.0 || fraction >= 1.0 {
            return self.compare(other, false);
        }
        self.disabled.cmp(&other.disabled).then(self.cost.part(fraction).total_cmp(&other.cost.part(fraction)))
    }

    fn fuzzily(&self, other: &Path, by: f64, first_rows: bool) -> Option<Ordering> {
        fuzzily((self.disabled, self.cost), (other.disabled, other.cost), by, first_rows)
    }
}

/// Whether a new way to get rows in no order replaces an old one, given by the switched off nodes and the cost of each (PG
/// `add_path`).
pub(crate) fn replaces(new: (u32, Cost), old: (u32, Cost)) -> bool {
    let better = |by| fuzzily(new, old, by, false);
    better(FUZZ) == Some(Ordering::Less) || better(FUZZ) == Some(Ordering::Equal) && better(EXACT) == Some(Ordering::Less)
}

/// Costs further apart than this differ, where [`FUZZ`] says that they are about the same.
const EXACT: f64 = 1.000_000_000_1;

/// PG `compare_path_costs_fuzzily`. `None`: each is better in one respect.
fn fuzzily((a_disabled, a): (u32, Cost), (b_disabled, b): (u32, Cost), by: f64, first_rows: bool) -> Option<Ordering> {
    if a_disabled != b_disabled {
        return Some(a_disabled.cmp(&b_disabled));
    }
    if a.total > b.total * by {
        return (!(first_rows && b.startup > a.startup * by)).then_some(Ordering::Greater);
    }
    if b.total > a.total * by {
        return (!(first_rows && a.startup > b.startup * by)).then_some(Ordering::Less);
    }
    Some(if a.startup > b.startup * by {
        Ordering::Greater
    } else if b.startup > a.startup * by {
        Ordering::Less
    } else {
        Ordering::Equal
    })
}

/// What the steps above some rows could use of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Goal {
    /// The order that the next step needs (PG `query_pathkeys`), or of which it can use a part.
    pub order: Vec<SortKeySpec>,
    /// The next step only needs rows together that are equal on the keys of `order`: any sequence and direction of them will
    /// do.
    pub any_sequence: bool,
    /// The `ORDER BY` of the query level.
    pub order_by: Vec<SortKeySpec>,
    /// PG `tuple_fraction`: the part of the rows that is read when below 1, their number from 1 on, 0 for all.
    pub fraction: f64,
    /// PG `limit_tuples`: a sort of these rows needs to keep no more.
    pub kept: Option<f64>,
    /// The rows are looked up this often with the values of an outer row, which conditions on them have.
    pub loops: Option<f64>,
    /// The caller judges the orders of the paths, for he knows more uses than `order`: none is cut short.
    pub every_order: bool,
    /// The level groups, sorts or compares its rows, so that a sub-select below is read as a whole.
    pub whole: bool,
}

impl Goal {
    /// Only a part of the rows is read.
    pub fn part(fraction: f64) -> Goal {
        Goal { fraction, ..Goal::default() }
    }

    pub fn first_rows(&self) -> bool {
        self.fraction > 0.0
    }

    /// Another order below a step that reads all rows.
    pub fn ordered(&self, order: Vec<SortKeySpec>, any_sequence: bool) -> Goal {
        Goal { order, any_sequence, kept: None, whole: true, ..self.clone() }
    }
}

/// The rows of a part of a query, and the ways to get them that are worth keeping, the cheapest first (PG `RelOptInfo`).
#[derive(Clone, Debug)]
pub(crate) struct Rel {
    pub paths: Vec<Rc<Path>>,
    /// Ways whose rows the participants of a `Gather` share out among them, the cheapest first (PG `partial_pathlist`).
    pub partial: Vec<Rc<Path>>,
    /// The next steps can be done in a worker, as far as the rows go (PG `consider_parallel`).
    pub consider_parallel: bool,
    /// A path that is dearer but quicker with its first rows is kept (PG `consider_startup`).
    first_rows: bool,
    /// What is equal in these rows.
    pub equal: Rc<Equal>,
}

impl Rel {
    pub fn new(first_rows: bool, equal: Rc<Equal>) -> Rel {
        Rel { paths: Vec::new(), partial: Vec::new(), consider_parallel: false, first_rows, equal }
    }

    /// The rows of a node that is planned already.
    pub fn of_node(st: &PlannerState<'_>, node: PlanNode, equal: Rc<Equal>) -> Rel {
        let path = Path::of_node(st, node);
        Rel { consider_parallel: path.safe, paths: vec![Rc::new(path)], partial: Vec::new(), first_rows: false, equal }
    }

    /// The rows of the same query level after another step.
    pub fn next(&self) -> Rel {
        Rel { paths: Vec::new(), partial: Vec::new(), consider_parallel: self.consider_parallel, first_rows: self.first_rows, equal: Rc::clone(&self.equal) }
    }

    /// The same rows, of which more is known.
    pub fn with_equal(self, equal: Rc<Equal>) -> Rel {
        Rel { equal, ..self }
    }

    /// The same step on every path.
    pub fn map(&self, mut step: impl FnMut(&Path) -> Result<Path>) -> Result<Rel> {
        let mut out = self.next();
        for path in &self.paths {
            out.add(step(path)?);
        }
        Ok(out)
    }

    /// Transform every path in place without re-running fuzzy `add_path` pruning (PG
    /// `apply_projection_to_path`), keeping paths sorted by `(disabled, cost.total)`.
    pub fn map_preserve(&self, mut step: impl FnMut(&Path) -> Result<Path>) -> Result<Rel> {
        let mut out = self.next();
        for path in &self.paths {
            out.paths.push(Rc::new(step(path)?));
        }
        out.paths.sort_by(|a, b| a.disabled.cmp(&b.disabled).then_with(|| a.cost.total.total_cmp(&b.cost.total)));
        Ok(out)
    }

    /// Keep `new` unless another path is as good in every respect, and drop those it beats (PG `add_path`).
    pub fn add(&mut self, new: Path) {
        let (mut at, mut i) = (0, 0);
        while let Some(old) = self.paths.get(i).cloned() {
            // Longer is better when one order starts with the other.
            let shorter = new.order.len().min(old.order.len());
            let order = (new.order[..shorter] == old.order[..shorter]).then(|| new.order.len().cmp(&old.order.len()));
            let (mut drop_old, mut drop_new) = (false, false);
            if let (Some(order), Some(costs)) = (order, new.fuzzily(&old, FUZZ, self.first_rows)) {
                match costs {
                    Ordering::Equal => match order {
                        Ordering::Greater => drop_old = new.rows <= old.rows && new.safe >= old.safe,
                        Ordering::Less => drop_new = new.rows >= old.rows && new.safe <= old.safe,
                        Ordering::Equal => {
                            drop_old = match new.safe.cmp(&old.safe) {
                                Ordering::Equal => match new.rows.total_cmp(&old.rows) {
                                    Ordering::Equal => new.fuzzily(&old, EXACT, self.first_rows) == Some(Ordering::Less),
                                    rows => rows.is_lt(),
                                },
                                safe => safe.is_gt(),
                            };
                            drop_new = !drop_old;
                        }
                    },
                    Ordering::Less => drop_old = order != Ordering::Less && new.rows <= old.rows && new.safe >= old.safe,
                    Ordering::Greater => drop_new = order != Ordering::Greater && new.rows >= old.rows && new.safe <= old.safe,
                }
            }
            if drop_old {
                self.paths.remove(i);
            } else {
                if (new.disabled, new.cost.total) >= (old.disabled, old.cost.total) {
                    at = i + 1;
                }
                i += 1;
            }
            if drop_new {
                return;
            }
        }
        self.paths.insert(at.min(self.paths.len()), Rc::new(new));
    }

    /// Keep the partial path `new` unless another one is as good, and drop those it beats (PG `add_partial_path`).
    pub fn add_partial(&mut self, new: Path) {
        let (mut accept_new, mut insert_at, mut i) = (true, 0, 0);
        while let Some(old) = self.partial.get(i).cloned() {
            let mut remove_old = false;
            let shorter = new.order.len().min(old.order.len());
            if new.order[..shorter] == old.order[..shorter] {
                let (longer, as_long) = (new.order.len() > old.order.len(), new.order.len() >= old.order.len());
                if new.disabled != old.disabled {
                    if new.disabled > old.disabled {
                        accept_new = longer;
                    } else {
                        remove_old = as_long;
                    }
                } else if new.cost.total > old.cost.total * FUZZ {
                    accept_new = longer;
                } else if old.cost.total > new.cost.total * FUZZ {
                    remove_old = as_long;
                } else if longer {
                    remove_old = true;
                } else if !as_long {
                    accept_new = false;
                } else if old.cost.total > new.cost.total * EXACT {
                    remove_old = true;
                } else {
                    accept_new = false;
                }
            }
            if remove_old {
                self.partial.remove(i);
            } else {
                if new.cost.total >= old.cost.total {
                    insert_at = i + 1;
                }
                i += 1;
            }
            if !accept_new {
                return;
            }
        }
        self.partial.insert(insert_at.min(self.partial.len()), Rc::new(new));
    }

    fn best(&self, better: impl Fn(&Path, &Path) -> Ordering) -> Result<&Rc<Path>> {
        let mut best: Option<&Rc<Path>> = None;
        for path in &self.paths {
            // Of two that cost the same, the one with the longer order (PG `set_cheapest`).
            let wins = |old: &Rc<Path>| better(path, old).then_with(|| if path.order.len() > old.order.len() && path.order.starts_with(&old.order) { Ordering::Less } else { Ordering::Equal }).is_lt();
            if best.is_none_or(wins) {
                best = Some(path);
            }
        }
        best.ok_or_else(|| PgError::internal("could not devise a query plan for the given query"))
    }

    /// PG `cheapest_total_path`.
    pub fn cheapest(&self) -> Result<&Rc<Path>> {
        self.best(|a, b| a.compare(b, false))
    }

    /// PG `cheapest_startup_path`.
    pub fn quickest(&self) -> Result<&Rc<Path>> {
        self.best(|a, b| a.compare(b, true))
    }

    /// The best one to read `fraction` of the rows, as [`Goal::fraction`] counts (PG `get_cheapest_fractional_path`).
    pub fn cheapest_part(&self, fraction: f64) -> Result<&Rc<Path>> {
        let mut best = self.cheapest()?;
        if fraction <= 0.0 {
            return Ok(best);
        }
        let fraction = if fraction >= 1.0 && best.rows > 0.0 { fraction / best.rows } else { fraction };
        for path in &self.paths {
            if !Rc::ptr_eq(path, best) && best.compare_part(path, fraction).is_gt() {
                best = path;
            }
        }
        Ok(best)
    }

    /// The best path that has at least the order `keys` (PG `get_cheapest_path_for_pathkeys`).
    pub fn sorted(&self, keys: &[SortKeySpec], by_startup: bool) -> Option<&Rc<Path>> {
        let mut best: Option<&Rc<Path>> = None;
        for path in self.paths.iter().filter(|p| self.equal.presorted(&p.order, keys) == keys.len()) {
            if best.is_none_or(|b| path.compare(b, by_startup).is_lt()) {
                best = Some(path);
            }
        }
        best
    }
}

/// `path` with its rows in the order `keys`, of which it gives `presorted` already (PG `create_sort_path`,
/// `create_incremental_sort_path`). `groups` estimates how many values the keys before that have.
pub(crate) fn sort(st: &PlannerState<'_>, path: &Path, keys: Vec<SortKeySpec>, presorted: usize, groups: f64, kept: Option<f64>) -> Path {
    let size = SortSize { rows: path.rows, width: path.width, kept, memory: st.ctx.options.work_mem };
    let (cost, disabled) = match presorted {
        0 => (path.cost.sorted(size), u32::from(!st.ctx.options.enable_sort)),
        _ => (path.cost.sorted_by_groups(size, groups), 0),
    };
    let order = keys.clone();
    let made = path.above(st, cost, move |st, input| crate::sort_limit::sort_node(st, input, keys.clone(), kept, presorted));
    Path { disabled: path.disabled + disabled, order, ..made }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(startup: f64, total: f64, disabled: u32) -> Path {
        let make: Make = Rc::new(|_: &mut PlannerState<'_>| Err(pgarbor_common::PgError::internal("not to be built")));
        let cost = Cost { startup, total };
        Path { disabled, cost, rows: 100.0, width: 4.0, order: Vec::new(), level: 0, parts: Vec::new(), prune: None, safe: false, workers: 0, make }
    }

    fn totals(rel: &Rel) -> Vec<f64> {
        rel.paths.iter().map(|p| p.cost.total).collect()
    }

    #[test]
    fn a_path_stays_only_while_nothing_else_is_better_in_every_way() {
        let mut rel = Rel::new(false, Rc::new(Equal::default()));
        rel.add(path(0.0, 100.0, 0));
        rel.add(path(20.0, 50.0, 0));
        // All rows are wanted, so an early first row is worth nothing.
        assert_eq!(totals(&rel), [50.0]);
        rel.add(path(0.0, 10.0, 1));
        assert_eq!(rel.cheapest().unwrap().cost.total, 50.0, "a disabled path costs more than any other");
        let mut rel = Rel::new(true, Rc::new(Equal::default()));
        rel.add(path(0.0, 100.0, 0));
        rel.add(path(20.0, 50.0, 0));
        assert_eq!(totals(&rel).len(), 2);
        rel.add(path(20.0, 120.0, 0));
        assert_eq!(totals(&rel).len(), 2, "dearer than another in both costs");
    }

    #[test]
    fn a_part_of_the_rows_takes_the_path_that_is_cheapest_for_it() {
        let mut rel = Rel::new(true, Rc::new(Equal::default()));
        rel.add(path(0.0, 100.0, 0));
        rel.add(path(20.0, 50.0, 0));
        // The lines cross where 100 f = 20 + 30 f.
        assert_eq!(rel.cheapest_part(0.2).unwrap().cost.total, 100.0);
        assert_eq!(rel.cheapest_part(0.4).unwrap().cost.total, 50.0);
        // From 1 on it is a number of rows, of 100 here.
        assert_eq!(rel.cheapest_part(20.0).unwrap().cost.total, 100.0);
        assert_eq!(rel.cheapest_part(0.0).unwrap().cost.total, 50.0, "0 stands for all rows");
    }
}
