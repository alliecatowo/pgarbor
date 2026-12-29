//! Which partitions of a table can have rows with given keys (PG `partprune.c` `get_matching_partitions`,
//! `partbounds.c`). The planner asks with the constants of a query, the executor with values it knows when it runs:
//! both follow the same [`PruneStep`]s over the same [`PartitionBounds`].
mod merge;
pub(crate) use merge::Side;
#[path = "partprune_bounds.rs"]
mod bounds;
pub use bounds::PartitionBounds;
use bounds::Bounds;
#[cfg(test)]
use bounds::HashBounds;

use std::collections::BTreeSet;

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

/// Strategies of btree operator classes. Hash classes only have equality.
pub const LESS: i16 = 1;
pub const LESS_EQUAL: i16 = 2;
pub const EQUAL: i16 = 3;
pub const GREATER_EQUAL: i16 = 4;
pub const GREATER: i16 = 5;

/// One value that a step compares with a key column.
#[derive(Clone, Debug, PartialEq)]
pub struct PruneValue {
    pub expr: BoundExpr,
    /// Support function to use: the comparison of the key's type with that of `expr`, or the function that hashes
    /// `expr`. 0 is the comparison of two values of the key's own type.
    pub proc: Oid,
}

/// What the executor needs to leave out subplans of an `Append` over a partitioned table (PG `PartitionPruneInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct PruneTree {
    pub bounds: std::sync::Arc<PartitionBounds>,
    /// Run once, when the plan starts: what they leave out is not part of the running plan.
    pub start: Vec<PruneStep>,
    /// Run at every start of the scan: what they leave out is not executed.
    pub scan: Vec<PruneStep>,
    /// Each partition the plan reads: its place in [`PartitionBounds::parts`] and what reads it.
    pub members: Vec<(usize, PruneMember)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PruneMember {
    /// The child of the `Append` with this number.
    Child(usize),
    /// A partitioned partition: its own partitions are children of the same `Append`.
    Below(Box<PruneTree>),
}

impl PruneTree {
    pub fn each_expr_mut(&mut self, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
        for step in self.start.iter_mut().chain(self.scan.iter_mut()) {
            for e in step.exprs_mut() {
                f(e)?;
            }
        }
        for (_, member) in &mut self.members {
            if let PruneMember::Below(tree) = member {
                tree.each_expr_mut(f)?;
            }
        }
        Ok(())
    }

    pub fn exprs<'a>(&'a self, out: &mut Vec<&'a BoundExpr>) {
        out.extend(self.start.iter().chain(&self.scan).flat_map(PruneStep::exprs));
        for (_, member) in &self.members {
            if let PruneMember::Below(tree) = member {
                tree.exprs(out);
            }
        }
    }

    /// Whether any level has steps of the given kind.
    /// The sub-plans without a test expression (init plans and correlated sub-plans) that the steps read.
    pub(crate) fn init_plans(&self, out: &mut Vec<u32>) {
        for e in self.start.iter().chain(&self.scan).flat_map(PruneStep::exprs) {
            e.walk(&mut |x| {
                if let ExprKind::SubPlan(sp) = &x.kind
                    && sp.test.is_none() {
                        out.push(sp.plan_id);
                    }
                true
            });
        }
        for (_, member) in &self.members {
            if let PruneMember::Below(tree) = member {
                tree.init_plans(out);
            }
        }
    }

    pub fn any_steps(&self, start: bool) -> bool {
        let own = if start { &self.start } else { &self.scan };
        !own.is_empty() || self.members.iter().any(|(_, m)| matches!(m, PruneMember::Below(t) if t.any_steps(start)))
    }

    /// The children that can have rows, by the start steps or else the scan steps.
    pub fn matching(&self, env: &CatalogEnv, start: bool, calls: &mut dyn PruneCalls, out: &mut BTreeSet<usize>) -> Result<()> {
        let steps = if start { &self.start } else { &self.scan };
        let found = if steps.is_empty() { None } else { Some(self.bounds.matching(env, steps, calls)?) };
        for (place, member) in &self.members {
            if found.as_ref().is_some_and(|f| !f.contains(place)) {
                continue;
            }
            match member {
                PruneMember::Child(i) => {
                    out.insert(*i);
                }
                PruneMember::Below(tree) => tree.matching(env, start, calls, out)?,
            }
        }
        Ok(())
    }

    /// The `count` children of the node are read from the last to the first.
    pub(crate) fn reverse(&mut self, count: usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at = count.saturating_sub(*at + 1),
                PruneMember::Below(tree) => tree.reverse(count),
            }
        }
    }

    /// Put in place of each child what `by` has for it.
    pub(crate) fn replace_children(&mut self, by: &[PruneMember]) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => {
                    if let Some(new) = by.get(*at) {
                        *member = new.clone();
                    }
                }
                PruneMember::Below(tree) => tree.replace_children(by),
            }
        }
    }

    /// The children that are read through this level and those below.
    pub(crate) fn children(&self, out: &mut Vec<usize>) {
        for (_, member) in &self.members {
            match member {
                PruneMember::Child(at) => out.push(*at),
                PruneMember::Below(tree) => tree.children(out),
            }
        }
    }

    /// The tree for the children of a node of which `at` gives the place for each one numbered here, and whether that child
    /// stands for several of them. One without a place is not read.
    pub(crate) fn placed(&self, at: &dyn Fn(usize) -> Option<(usize, bool)>) -> PruneTree {
        let mut members = Vec::with_capacity(self.members.len());
        for (place, member) in &self.members {
            let member = match member {
                PruneMember::Child(i) => at(*i).map(|(to, _)| PruneMember::Child(to)),
                PruneMember::Below(tree) => {
                    let mut read = Vec::new();
                    tree.children(&mut read);
                    let to: BTreeSet<(usize, bool)> = read.iter().filter_map(|i| at(*i)).collect();
                    match (to.len(), to.first()) {
                        (0, _) => None,
                        (1, Some((to, true))) => Some(PruneMember::Child(*to)),
                        _ => Some(PruneMember::Below(Box::new(tree.placed(at)))),
                    }
                }
            };
            members.extend(member.map(|m| (*place, m)));
        }
        PruneTree { bounds: self.bounds.clone(), start: self.start.clone(), scan: self.scan.clone(), members }
    }

    /// Change the number of every child.
    pub(crate) fn renumber(&mut self, to: &dyn Fn(usize) -> usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at = to(*at),
                PruneMember::Below(tree) => tree.renumber(to),
            }
        }
    }

    /// Make one child of the node of each run of `counts` children, numbered in their order. Gives, for the runs of
    /// several, the tree of the node of their own.
    pub(crate) fn group(&mut self, counts: &[usize]) -> Vec<Option<Box<PruneTree>>> {
        let mut runs = Vec::with_capacity(counts.len());
        let mut place = Vec::new();
        let mut next = 0;
        let mut start = 0;
        for &count in counts {
            runs.push((start, count, next));
            place.extend(std::iter::repeat_n(next, count));
            start += count;
            next += usize::from(count > 0);
        }
        let mut own: Vec<Option<Box<PruneTree>>> = counts.iter().map(|_| None).collect();
        for (_, member) in &mut self.members {
            let mut read = Vec::new();
            match member {
                PruneMember::Child(at) => read.push(*at),
                PruneMember::Below(tree) => tree.children(&mut read),
            }
            let Some(first) = read.iter().copied().min() else { continue };
            let run = runs.iter().position(|(start, count, _)| (*start..start + count).contains(&first));
            let Some((run, &(start, count, to))) = run.and_then(|r| Some((r, runs.get(r)?))) else { continue };
            match member {
                PruneMember::Below(tree) if count > 1 => {
                    let mut tree = tree.clone();
                    tree.renumber(&|at| at - start.min(at));
                    if let Some(slot) = own.get_mut(run) {
                        *slot = Some(tree);
                    }
                    *member = PruneMember::Child(to);
                }
                PruneMember::Below(tree) => tree.renumber(&|at| place.get(at).copied().unwrap_or(at)),
                PruneMember::Child(at) => *at = to,
            }
        }
        own
    }

    /// Number the children from `by` on: they come after those of others.
    pub(crate) fn shift(&mut self, by: usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at += by,
                PruneMember::Below(tree) => tree.shift(by),
            }
        }
    }

    /// Number the children that stay and forget the others, and the start steps too.
    pub fn keep(&mut self, kept: &BTreeSet<usize>) {
        self.keep_with(kept, true);
    }

    /// `keep` for a pass in which some value was not known yet: the start steps stay for the executor, which
    /// runs them when the plan starts.
    pub fn keep_undecided(&mut self, kept: &BTreeSet<usize>) {
        self.keep_with(kept, false);
    }

    fn keep_with(&mut self, kept: &BTreeSet<usize>, forget_start: bool) {
        if forget_start {
            self.start.clear();
        }
        self.members.retain_mut(|(_, member)| match member {
            PruneMember::Child(i) => {
                let at = kept.range(..*i).count();
                let stays = kept.contains(i);
                *i = at;
                stays
            }
            PruneMember::Below(tree) => {
                tree.keep_with(kept, forget_start);
                true
            }
        });
    }
}

/// One step of finding partitions. The result of the last one counts.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum PruneStep {
    /// The partitions with keys that compare like this with `values`, which belong to the first key columns, in order.
    /// Those in `nulls` (hash partitions) are NULL and have no value.
    Compare {
        /// `None` is `<>`, or no comparison at all if there are no values: all keys that are not NULL.
        strategy: Option<i16>,
        values: Vec<PruneValue>,
        nulls: Vec<usize>,
    },
    /// The partitions that any or all of these earlier steps found. None at all stand for every partition.
    Combine { any: bool, of: Vec<usize> },
}

impl PruneStep {
    pub fn exprs(&self) -> impl Iterator<Item = &BoundExpr> {
        let values: &[PruneValue] = match self {
            PruneStep::Compare { values, .. } => values,
            PruneStep::Combine { .. } => &[],
        };
        values.iter().map(|v| &v.expr)
    }
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut BoundExpr> {
        let values: &mut [PruneValue] = match self {
            PruneStep::Compare { values, .. } => values,
            PruneStep::Combine { .. } => &mut [],
        };
        values.iter_mut().map(|v| &mut v.expr)
    }
}

/// How a step gets at values and support functions.
pub trait PruneCalls {
    /// The value of `e`, or `None` when it cannot be known yet (a stable function of a parameter, at planning time).
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>>;
    /// Call support function `proc`, which takes no NULL. Returns `Ok(None)` when it cannot be evaluated yet.
    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>>;
    /// Whether a value was unknown in this pass, so that the start steps have to stay for the executor.
    fn left_unknown(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[path = "partprune_tests.rs"]
mod prune_tree_tests;
