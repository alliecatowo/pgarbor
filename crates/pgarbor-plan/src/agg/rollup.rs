//! Paths of an aggregation with grouping sets (PG `preprocess_grouping_sets`, `consider_groupingsets_paths`).
//!
//! The sets are covered by as few chains as possible, each set of a chain containing the next one, so that one sort order
//! serves a whole chain: a rollup. A rollup is either computed over rows in that order, or each of its sets in a hash table.

use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::catalog_data::Volatility;

use super::{key_expr, Parts};
use crate::cost;
use crate::logical::LogicalAggregate;
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AggStrategy, Rollup, SortKeySpec};
use crate::scan_cost::Cost;
use crate::context::PlannerState;

/// One chain of sets, the longest first. The members of each are a prefix of those of the first, in the order of the keys.
#[derive(Clone)]
struct Chain {
    sets: Vec<Vec<usize>>,
    keys: Vec<SortKeySpec>,
    groups: Vec<f64>,
    hashable: bool,
}

/// What the grouping keys allow.
pub(super) struct Keys {
    /// For each group key: it can only be hashed.
    pub hash_only: Vec<bool>,
    /// For each group key: it can be hashed.
    pub hashable: Vec<bool>,
}

/// The shortest set of chains that holds all `sets`, which come shortest first (PG `extract_rollup_sets`: a maximum
/// matching of each set with one that contains it, found as Hopcroft and Karp do).
fn chains_of(sets: &[Vec<usize>]) -> Vec<Vec<Vec<usize>>> {
    let empty = sets.iter().take_while(|s| s.is_empty()).count();
    if empty == sets.len() {
        return vec![sets.to_vec()];
    }
    let same = |a: &[usize], b: &[usize]| a.len() == b.len() && a.iter().all(|m| b.contains(m));
    // Sets with the same members count as one. Nodes are numbered from 1; 0 stands for none.
    let mut nodes: Vec<Vec<Vec<usize>>> = vec![Vec::new()];
    for set in &sets[empty..] {
        match nodes.iter().skip(1).position(|n| same(&n[0], set)) {
            Some(at) => nodes[at + 1].push(set.clone()),
            None => nodes.push(vec![set.clone()]),
        }
    }
    let count = nodes.len() - 1;
    // For each set the smaller ones it contains, in the order they are tried.
    let below: Vec<Vec<usize>> = (0..=count)
        .map(|u| {
            (1..u)
                .filter(|&v| nodes[v][0].len() < nodes[u][0].len() && nodes[v][0].iter().all(|m| nodes[u][0].contains(m)))
                .collect()
        })
        .collect();
    let (mut smaller, mut larger) = (vec![0usize; count + 1], vec![0usize; count + 1]);
    loop {
        let mut distance = vec![usize::MAX; count + 1];
        let mut queue: Vec<usize> = (1..=count).filter(|&u| smaller[u] == 0).collect();
        for &u in &queue {
            distance[u] = 0;
        }
        let mut at = 0;
        while let Some(&u) = queue.get(at) {
            at += 1;
            if distance[u] < distance[0] {
                for &v in &below[u] {
                    let next = larger[v];
                    if distance[next] == usize::MAX {
                        distance[next] = distance[u] + 1;
                        if next != 0 {
                            queue.push(next);
                        }
                    }
                }
            }
        }
        if distance[0] == usize::MAX {
            break;
        }
        for u in 1..=count {
            if smaller[u] == 0 {
                augment(u, &below, &mut distance, &mut smaller, &mut larger);
            }
        }
    }
    let mut chain_of = vec![0usize; count + 1];
    let mut chains: Vec<Vec<Vec<usize>>> = Vec::new();
    for i in 1..=count {
        let (above, under) = (larger[i], smaller[i]);
        chain_of[i] = if above > 0 && above < i {
            chain_of[above]
        } else if under > 0 && under < i {
            chain_of[under]
        } else {
            chains.push(Vec::new());
            chains.len() - 1
        };
        chains[chain_of[i]].extend(nodes[i].iter().cloned());
    }
    if let Some(first) = chains.first_mut() {
        first.splice(0..0, std::iter::repeat_with(Vec::new).take(empty));
    }
    chains
}

fn augment(u: usize, below: &[Vec<usize>], distance: &mut [usize], smaller: &mut [usize], larger: &mut [usize]) -> bool {
    if u == 0 {
        return true;
    }
    if distance[u] == usize::MAX {
        return false;
    }
    let next = distance[u] + 1;
    for &v in &below[u] {
        if distance[larger[v]] == next && augment(larger[v], below, distance, smaller, larger) {
            larger[v] = u;
            smaller[u] = v;
            return true;
        }
    }
    distance[u] = usize::MAX;
    false
}

/// The column order of a chain that comes shortest first, following `wanted` as far as it goes, and the sets longest first
/// (PG `reorder_grouping_sets`).
fn reorder(chain: Vec<Vec<usize>>, mut wanted: &[usize]) -> Vec<Vec<usize>> {
    let mut previous: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(chain.len());
    for set in chain {
        let mut new: Vec<usize> = set.into_iter().filter(|m| !previous.contains(m)).collect();
        new.dedup();
        while wanted.len() > previous.len() && !new.is_empty() {
            let next = wanted[previous.len()];
            match new.iter().position(|&m| m == next) {
                Some(at) => {
                    previous.push(new.remove(at));
                }
                None => wanted = &[],
            }
        }
        previous.extend(new);
        out.push(previous.clone());
    }
    out.reverse();
    out
}

/// Which `items` to take so that they weigh no more than `capacity` and are as many as can be (PG `DiscreteKnapsack` with
/// equal values).
fn lightest(weights: &[(usize, f64)], mut capacity: f64) -> Vec<usize> {
    let mut sorted = weights.to_vec();
    sorted.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut taken = Vec::new();
    for (item, weight) in sorted {
        if weight > capacity {
            break;
        }
        capacity -= weight;
        taken.push(item);
    }
    taken
}

fn varies(e: &BoundExpr) -> bool {
    e.any(&mut |n: &BoundExpr| matches!(n.kind, ExprKind::Column(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
        || e.volatility() == Volatility::Volatile
        || e.contains_srf()
}

/// One way to run the rollups over `below`, in the order PostgreSQL prints and runs them.
struct Way {
    rollups: Vec<(Chain, bool)>,
}

pub(super) struct Planning<'a> {
    pub a: &'a LogicalAggregate,
    pub parts: Parts,
    pub keys: Keys,
    pub set_groups: Vec<f64>,
    pub input_rows: f64,
    pub work: f64,
    pub width: f64,
    /// Cost of the conditions on a group.
    pub test: f64,
    /// Share of the groups they keep.
    pub kept: f64,
    pub ordered_aggregates: bool,
}

/// The keys of a rollup as the sort below computes them: those that vary, plus literal constants (PG 18.7 keeps
/// constant grouping-set keys in `group_pathkeys`, so `GROUPING SETS (1, 2)` sorts by `(1)` and `ROLLUP(1)`
/// prefers `MixedAggregate`), each by what it computes from an input row.
fn sorted_keys(st: &PlannerState, keys: &[SortKeySpec]) -> Vec<SortKeySpec> {
    let computed = keys.iter().map(|k| SortKeySpec { expr: key_expr(st, &k.expr).clone(), ..k.clone() });
    let mut out: Vec<SortKeySpec> = Vec::new();
    for key in computed.filter(|k| varies(&k.expr) || matches!(k.expr.kind, ExprKind::Const(_))) {
        // Rows sorted by an expression are sorted by it (PG `pathkey_is_redundant`).
        if !out.iter().any(|k| k.expr == key.expr && k.using_op == key.using_op) {
            out.push(key);
        }
    }
    out
}

impl Planning<'_> {
    fn chain(&self, sets: Vec<Vec<usize>>, order_by: &[SortKeySpec]) -> Chain {
        let groups = sets.iter().map(|s| self.groups_of(s)).collect();
        let keys: Vec<SortKeySpec> = sets
            .first()
            .into_iter()
            .flatten()
            .filter_map(|&m| self.a.group_exprs.get(m))
            .map(|g| {
                let asked = order_by.iter().find(|k| k.using_op.is_none() && k.expr == *g).cloned();
                asked.unwrap_or_else(|| SortKeySpec { expr: g.clone(), descending: false, nulls_first: false, collation: 0, using_op: None })
            })
            .collect();
        let hashable = sets.iter().flatten().all(|&m| self.keys.hashable.get(m) == Some(&true));
        Chain { sets, keys, groups, hashable }
    }

    fn groups_of(&self, set: &[usize]) -> f64 {
        let given = self.a.grouping_sets.iter().flatten().position(|s| s.len() == set.len() && s.iter().all(|m| set.contains(m)));
        given.and_then(|i| self.set_groups.get(i).copied()).unwrap_or(1.0)
    }

    /// A rollup for one set that is hashed.
    fn hashed_set(&self, set: Vec<usize>) -> (Chain, bool) {
        (self.chain(vec![set], &[]), true)
    }

    fn table_bytes(&self, width: f64, groups: f64) -> f64 {
        groups * (32.0 + ((16.0 + width) / 8.0).ceil() * 8.0 + 8.0 * self.a.aggrefs.len() as f64)
    }

    fn add(&self, st: &PlannerState, out: &mut Rel, below: &Path, way: Way) -> Result<()> {
        let mut cost = Cost { startup: 0.0, total: 0.0 };
        let mut disabled = below.disabled;
        let nothing = Cost { startup: 0.0, total: 0.0 };
        let (mut rows, mut groups_in_all, mut first_sorted) = (0.0, 0.0, true);
        let mixed = way.rollups.iter().any(|(_, hashed)| !*hashed);
        for (at, (chain, hashed)) in way.rollups.iter().enumerate() {
            let groups: f64 = chain.groups.iter().sum();
            let width = chain.keys.len();
            let from = if at == 0 { below.cost } else { nothing };
            // Grouping sets are always an `Agg` node (PG `create_groupingsets_path` costs each rollup with `cost_agg`, never
            // `cost_group`), which charges for every group it emits, aggregates or none.
            let step = if *hashed {
                disabled += u32::from(!st.ctx.options.enable_hashagg);
                let mut step = from.hashed(self.input_rows, groups, width, self.work);
                // A MixedAggregate hands out its sorted groups as its input comes (PG costs AGG_MIXED so).
                if at == 0 && mixed {
                    step.startup = from.startup;
                }
                step.spilled(self.input_rows, below.width, groups, self.a.aggrefs.len(), st.ctx.options.hash_mem)
            } else if at == 0 || first_sorted {
                from.grouped(self.input_rows, groups, width, self.work, true)
            } else {
                let keys = sorted_keys(st, &chain.keys);
                let sorted = crate::upper::sort_path(st, &self.a.input, below, &keys, 0, None)?;
                disabled += sorted.disabled.saturating_sub(below.disabled);
                let sort = Cost { startup: sorted.cost.startup - below.cost.total, total: sorted.cost.total - below.cost.total };
                sort.grouped(self.input_rows, groups, width, self.work, true)
            };
            first_sorted &= *hashed;
            if at == 0 {
                cost = step;
            } else {
                cost.total += step.total;
            }
            rows += (groups * self.kept).max(1.0);
            groups_in_all += groups;
        }
        cost.total += self.test * cost::CPU_OPERATOR_COST * groups_in_all;

        let mut parts = self.parts.clone();
        let strategy = if way.rollups.iter().any(|(_, hashed)| *hashed) {
            AggStrategy::Hashed
        } else if way.rollups.iter().all(|(chain, _)| chain.sets.iter().all(Vec::is_empty)) {
            AggStrategy::Plain
        } else {
            AggStrategy::Sorted
        };
        let order = if strategy == AggStrategy::Sorted && way.rollups.len() == 1 {
            // A single sorted rollup emits rows ordered by the shortest set (common prefix of all sets).
            let (chain, _) = &way.rollups[0];
            let prefix = chain.sets.last().map_or(0, Vec::len);
            if prefix > 0 && prefix <= chain.keys.len() {
                chain.keys[..prefix].to_vec()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let mut sets = Vec::new();
        parts.expected_groups = Vec::new();
        for (chain, hashed) in way.rollups {
            parts.rollups.push(Rollup { hashed, sets: chain.sets.len(), keys: chain.keys });
            parts.expected_groups.extend(chain.groups);
            sets.extend(chain.sets);
        }
        parts.grouping_sets = Some(sets);
        let parts = Rc::new(parts);
        let input = below.clone();
        let path = Path::new(st, cost, rows, self.width, move |st| parts.node(st, strategy, |st| input.build(st)));
        out.add(Path { order, disabled, ..path });
        Ok(())
    }

    pub(super) fn paths(mut self, st: &mut PlannerState, goal: Goal) -> Result<Rel> {
        // PG `expand_grouping_sets` puts the shortest sets first.
        let mut sets: Vec<Vec<usize>> = self.a.grouping_sets.clone().unwrap_or_default();
        sets.sort_by_key(Vec::len);
        let (unsortable, sortable): (Vec<_>, Vec<_>) =
            sets.into_iter().partition(|s| s.iter().any(|&m| self.keys.hash_only.get(m) == Some(&true)));
        let chains = if sortable.is_empty() { Vec::new() } else { chains_of(&sortable) };
        // ORDER BY decides the column order only if one sort serves all sets.
        let single = chains.len() == 1;
        let mut wanted = Vec::new();
        if single {
            for key in &goal.order_by {
                match self.a.group_exprs.iter().position(|g| *g == key.expr) {
                    Some(at) if key.using_op.is_none() => wanted.push(at),
                    _ => break,
                }
            }
        }
        let order_by: &[SortKeySpec] = if single { &goal.order_by } else { &[] };
        let mut chains: Vec<Chain> = chains.into_iter().map(|c| self.chain(reorder(c, &wanted), order_by)).collect();
        // A key with one value in all rows orders nothing, and no sort has to be given it.
        let first_keys: Vec<SortKeySpec> = chains.first().map(|c| sorted_keys(st, &c.keys)).unwrap_or_default();

        let input = crate::upper::paths(st, &self.a.input, goal.ordered(first_keys.clone(), true))?;
        self.input_rows = input.cheapest()?.rows.max(1.0);
        // A key the input's conditions make constant, or equal to one before it, needs no sorting.
        // Literal constant grouping-set keys keep their pathkey in PG 18.7 (`group_pathkeys`).
        let mut kept: Vec<SortKeySpec> = Vec::with_capacity(first_keys.len());
        for k in &first_keys {
            if matches!(k.expr.kind, ExprKind::Const(_))
                || k.using_op.is_some()
                || !input.equal.redundant(&k.expr, &kept)
            {
                kept.push(k.clone());
            }
        }
        let first_keys = kept;
        for set in self.a.grouping_sets.iter().flatten() {
            let exprs: Vec<BoundExpr> = set.iter().filter_map(|&i| self.a.group_exprs.get(i).cloned()).collect();
            let groups =
                if exprs.is_empty() { 1.0 } else { crate::join_size::groups(st, &self.a.input, &exprs, self.input_rows)?.0 };
            self.set_groups.push(groups);
        }
        for chain in &mut chains {
            chain.groups = chain.sets.iter().map(|s| self.groups_of(s)).collect();
        }
        let mut out = Rel::new(goal.first_rows(), Rc::default());
        let hashing = !self.ordered_aggregates || !unsortable.is_empty();
        let budget = st.ctx.options.hash_mem;
        let unsorted: Vec<(Chain, bool)> = unsortable.iter().rev().map(|s| self.hashed_set(s.clone())).collect();

        if !chains.is_empty() {
            for path in &input.paths {
                let Some(sorted) = crate::upper::in_order(st, &self.a.input, &input, path, &first_keys, None)? else { continue };
                if unsortable.is_empty() {
                    self.add(st, &mut out, &sorted, Way { rollups: chains.iter().map(|c| (c.clone(), false)).collect() })?;
                }
                if !hashing || !chains.iter().any(|c| c.hashable && !c.keys.is_empty()) {
                    continue;
                }
                // Hash the sets of as many of the further rollups as have room.
                // What the sets that no sort can serve need comes off first.
                let fixed: f64 = unsorted.iter().flat_map(|(c, _)| &c.groups).sum();
                let room = budget - self.table_bytes(sorted.width, fixed);
                // The sizes are counted in twentieths of the room per rollup, rounded down, as PostgreSQL packs them.
                let scale = (room / (20.0 * chains.len() as f64)).max(1.0);
                let weights: Vec<(usize, f64)> = chains
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter(|(_, c)| c.hashable)
                    .map(|(i, c)| (i, (self.table_bytes(sorted.width, c.groups.iter().sum()) / scale).floor()))
                    .collect();
                let chosen = if room > 0.0 && chains.len() > 1 { lightest(&weights, (room / scale).floor()) } else { Vec::new() };
                if chosen.is_empty() && unsortable.is_empty() {
                    continue;
                }
                // Each table goes in front, so they print in the reverse of the order of their rollups.
                let mut chosen = chosen;
                chosen.sort_unstable();
                let mut rollups = unsorted.clone();
                for &i in &chosen {
                    for set in chains.get(i).into_iter().flat_map(|c| &c.sets) {
                        rollups.insert(0, self.hashed_set(set.clone()));
                    }
                }
                rollups.extend(chains.iter().enumerate().filter(|(i, _)| !chosen.contains(i)).map(|(_, c)| (c.clone(), false)));
                self.add(st, &mut out, &sorted, Way { rollups })?;
            }
        }

        let all_hashable = chains.iter().all(|c| c.hashable || c.keys.is_empty());
        if hashing && all_hashable {
            let cheapest = input.cheapest()?.clone();
            // Rows that come in the order of the first rollup are grouped as they come.
            let as_they_come = !first_keys.is_empty()
                && crate::upper::resequenced(&input.equal, &cheapest.order, &first_keys)
                    .is_some_and(|(keys, matched)| matched == first_keys.len() && keys == first_keys);
            let mut rollups = unsorted.clone();
            let mut empty = Vec::new();
            let mut tables = 0.0;
            for chain in chains.iter().skip(usize::from(as_they_come)) {
                for (set, groups) in chain.sets.iter().zip(&chain.groups) {
                    if set.is_empty() {
                        empty.push(set.clone());
                    } else {
                        tables += groups;
                        rollups.push(self.hashed_set(set.clone()));
                    }
                }
            }
            if !rollups.is_empty() && (self.table_bytes(cheapest.width, tables) <= budget || chains.is_empty()) {
                if as_they_come {
                    rollups.extend(chains.first().map(|c| (c.clone(), false)));
                } else if !empty.is_empty() {
                    rollups.push((self.chain(empty, &[]), false));
                }
                self.add(st, &mut out, &cheapest, Way { rollups })?;
            }
        }
        // Nothing fits in memory and nothing can be sorted: hash all the same.
        if out.paths.is_empty() {
            let cheapest = input.cheapest()?.clone();
            if chains.is_empty() {
                self.add(st, &mut out, &cheapest, Way { rollups: unsorted })?;
            } else {
                let sorted = crate::upper::sort_path(st, &self.a.input, &cheapest, &first_keys, 0, None)?;
                let mut rollups = unsorted;
                rollups.extend(chains.iter().map(|c| (c.clone(), false)));
                self.add(st, &mut out, &sorted, Way { rollups })?;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cube_takes_as_many_chains_as_postgresql() {
        // GROUP BY CUBE(a, b): PostgreSQL has the rollups (a, b), (a), () and (b).
        let sets = vec![vec![], vec![0], vec![1], vec![0, 1]];
        let chains: Vec<_> = chains_of(&sets).into_iter().map(|c| reorder(c, &[])).collect();
        assert_eq!(chains, vec![vec![vec![0, 1], vec![0], vec![]], vec![vec![1]]]);
    }

    #[test]
    fn sorted_keys_keeps_literal_constants() -> Result<()> {
        use crate::context::{PlanContext, PlanOptions};
        use pgarbor_catalog::testing;
        use pgarbor_types::{Datum, TypeId};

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
        let mut st = PlannerState::new(&ctx);
        let key = |expr: BoundExpr| SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None };
        let one = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let keys = vec![key(one.clone()), key(one.clone()), key(col.clone())];
        let got = sorted_keys(&st, &keys);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].expr, one);
        assert_eq!(got[1].expr, col);
        Ok(())
    }
}
