//! Costs of the ways to join two inputs (PG `costsize.c`: `cost_material`, `cost_memoize_rescan`, `cost_rescan` and the
//! `initial_cost_*` and `final_cost_*` functions).
use crate::cost::{cpu_operator_cost, cpu_tuple_cost, seq_page_cost};
use crate::plan::{Estimate, JoinType, NodeKind, PlanNode};
use crate::relstats::clamp_rows;
use crate::scan_cost::{Cost, SortSize};

const PAGE: f64 = 8192.0;

/// An input of a join.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Input {
    pub cost: Cost,
    /// What reading it once more costs.
    pub again: Cost,
    pub rows: f64,
    /// Bytes of a row.
    pub width: f64,
}

fn aligned(bytes: f64) -> f64 {
    (bytes / 8.0).ceil() * 8.0
}

/// `relation_byte_size`.
fn stored_bytes(rows: f64, width: f64) -> f64 {
    rows * (24.0 + aligned(width))
}

impl Input {
    pub fn of(node: &PlanNode) -> Input {
        let Estimate { startup_cost: startup, total_cost: total, rows, width } = node.est;
        let cost = Cost { startup, total };
        let rows = rows.max(1.0);
        Input { cost, again: rescanned(node, cost, rows), rows, width: f64::from(width) }
    }

    fn run(&self) -> f64 {
        self.cost.total - self.cost.startup
    }

    fn pages(&self) -> f64 {
        (stored_bytes(self.rows, self.width) / PAGE).ceil()
    }

    pub fn sorted(self, memory: f64) -> Input {
        let cost = self.cost.sorted(SortSize { rows: self.rows, width: self.width, kept: None, memory });
        Input { cost, again: Cost { startup: 0.0, total: cpu_operator_cost() * self.rows }, ..self }
    }

    /// With the rows kept, so that reading them again costs next to nothing.
    pub fn kept(self, memory: f64) -> Input {
        let spilled = if stored_bytes(self.rows, self.width) > memory { seq_page_cost() * self.pages() } else { 0.0 };
        let total = self.cost.total + 2.0 * cpu_operator_cost() * self.rows + spilled;
        let again = Cost { startup: 0.0, total: cpu_operator_cost() * self.rows + spilled };
        Input { cost: Cost { startup: self.cost.startup, total }, again, ..self }
    }
}

/// `cost_rescan`.
fn rescanned(node: &PlanNode, cost: Cost, rows: f64) -> Cost {
    let kept = |per_row: f64| Cost { startup: 0.0, total: per_row * rows };
    match &node.kind {
        NodeKind::Filter(n) => rescanned(&n.input, cost, rows),
        NodeKind::Project(n) => rescanned(&n.input, cost, rows),
        NodeKind::FunctionScan(_) | NodeKind::HashJoin(_) => Cost { startup: 0.0, total: cost.total - cost.startup },
        NodeKind::CteScan(_) | NodeKind::WorkTableScan(_) => kept(cpu_tuple_cost()),
        NodeKind::Materialize(_) => kept(cpu_operator_cost()),
        NodeKind::Sort(n) if n.presorted == 0 => kept(cpu_operator_cost()),
        _ => cost,
    }
}

/// Whether the node keeps its rows anyway (`ExecMaterializesOutput`).
pub(crate) fn keeps_rows(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Filter(n) => keeps_rows(&n.input),
        NodeKind::Project(n) => keeps_rows(&n.input),
        // An incremental sort keeps only the rows of one group.
        NodeKind::Sort(n) => n.presorted == 0,
        NodeKind::Materialize(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::CteScan(_)
        | NodeKind::WorkTableScan(_)
        | NodeKind::TransitionScan(_) => true,
        _ => false,
    }
}

/// What is known about the pairs of rows a join finds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pairs {
    pub join: JoinType,
    /// Pairs that pass the equalities on the keys.
    pub on_keys: f64,
    /// Share of the outer rows that find a partner, and the partners such a row has, if the search for them ends with
    /// the first one: in a semijoin, an antijoin, or when the inner rows are unique (`SemiAntiJoinFactors`).
    pub first_only: Option<(f64, f64)>,
}

fn per_pair(filter: f64) -> f64 {
    cpu_tuple_cost() + filter * cpu_operator_cost()
}

/// A nested loop. `filter` counts the operators evaluated for each pair of rows. `searched` if the inner side finds the
/// partners of an outer row by all the conditions.
pub(crate) fn nested(outer: Input, inner: Input, pairs: Pairs, filter: f64, searched: bool) -> Cost {
    // PG `initial_cost_nestloop`: a relation known to give no rows still counts as one here.
    let one = |mut side: Input| {
        side.rows = if side.rows <= 0.0 { 1.0 } else { side.rows };
        side
    };
    let (outer, inner) = (one(outer), one(inner));
    let startup = outer.cost.startup + inner.cost.startup;
    let mut run = outer.run() + (outer.rows - 1.0).max(0.0) * inner.again.startup;
    let (first, again) = (inner.run(), inner.again.total - inner.again.startup);
    let tested;
    if let Some((share, partners)) = pairs.first_only {
        let mut matched = (outer.rows * share).round_ties_even();
        let mut unmatched = outer.rows - matched;
        let read = 2.0 / (partners + 1.0);
        let mut both = matched * inner.rows * read;
        if searched {
            run += first * read + (matched - 1.0).max(0.0) * again * read;
            run += unmatched * again / inner.rows;
        } else {
            both += unmatched * inner.rows;
            run += first;
            if unmatched >= 1.0 {
                unmatched -= 1.0;
            } else {
                matched -= 1.0;
            }
            run += matched.max(0.0) * again * read + unmatched.max(0.0) * again;
        }
        tested = both;
    } else {
        tested = outer.rows * inner.rows;
        run += first + (outer.rows - 1.0).max(0.0) * again;
    }
    Cost { startup, total: startup + run + per_pair(filter) * tested }
}

/// Buckets and batches of the hash table for `rows` rows of `width` bytes (`ExecChooseHashTableSize`).
pub(crate) fn hash_table(rows: f64, width: f64, memory: f64) -> (f64, f64) {
    const POINTER: f64 = 8.0;
    let power = |n: f64| 2f64.powf(n.max(1.0).log2().ceil());
    let tuple = 16.0 + 16.0 + aligned(width);
    let bytes = rows.max(1.0) * tuple;
    let most = 2f64.powf((memory / POINTER).log2().floor());
    let mut buckets = power(rows).clamp(1024.0, most.max(1024.0));
    if bytes + buckets * POINTER <= memory {
        return (buckets, 1.0);
    }
    buckets = power(memory / (tuple + POINTER)).min(most);
    let batches = (bytes / (memory - buckets * POINTER).max(1.0)).ceil();
    (buckets, power(batches.max(2.0)))
}

/// A hash join on `keys` keys. `bucket` is the share of the inner rows in the bucket of an outer row.
pub(crate) fn hashed(outer: Input, inner: Input, pairs: Pairs, keys: usize, bucket: f64, filter: f64, memory: f64) -> Cost {
    let compare = keys as f64 * cpu_operator_cost();
    let (buckets, batches) = hash_table(inner.rows, inner.width, memory);
    let mut startup = outer.cost.startup + inner.cost.total + (compare + cpu_tuple_cost()) * inner.rows;
    let mut run = outer.run() + compare * outer.rows;
    if batches > 1.0 {
        startup += seq_page_cost() * inner.pages();
        run += seq_page_cost() * (inner.pages() + 2.0 * outer.pages());
    }
    let found = if let Some((share, partners)) = pairs.first_only {
        let matched = (outer.rows * share).round_ties_even();
        let unmatched = outer.rows - matched;
        run += compare * matched * clamp_rows(inner.rows * bucket * 2.0 / (partners + 1.0)) * 0.5;
        // Most of the others meet an empty bucket.
        run += compare * unmatched * clamp_rows(inner.rows / (buckets * batches)) * 0.05;
        if pairs.join == JoinType::Anti { unmatched } else { matched }
    } else {
        run += compare * outer.rows * clamp_rows(inner.rows * bucket) * 0.5;
        pairs.on_keys
    };
    Cost { startup, total: startup + run + per_pair(filter) * found }
}

/// The part of a sorted input a merge join reads: from the row where the other one begins to where that ends, as shares.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Span {
    pub start: f64,
    pub end: f64,
}

/// A merge join, and whether the inner rows are kept to be read again.
pub(crate) struct Merged {
    pub cost: Cost,
    pub kept: bool,
}

/// How a merge join treats its inner input.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InnerRows {
    /// There is a sort for them.
    pub sorted: bool,
    /// Their node can go back to a row it returned before.
    pub goes_back: bool,
    /// No row is ever read again.
    pub once: bool,
    pub may_keep: bool,
}

/// Cost parameters for a merge join beyond the two inputs and pair cardinality.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MergeCostParams {
    pub spans: [Span; 2],
    pub keys: usize,
    pub filter: f64,
    pub how: InnerRows,
    pub memory: f64,
}

/// A merge join on `params.keys` keys of the sorted inputs.
pub(crate) fn merged(outer: Input, inner: Input, pairs: Pairs, params: MergeCostParams) -> Merged {
    let MergeCostParams { spans, keys, filter, how, memory } = params;
    let [outer_span, inner_span] = spans;
    let skipped = [(outer.rows * outer_span.start).round_ties_even(), (inner.rows * inner_span.start).round_ties_even()];
    let read = [clamp_rows(outer.rows * outer_span.end), clamp_rows(inner.rows * inner_span.end)];
    let part = |i: &Input, s: Span| (i.cost.startup + i.run() * s.start, i.run() * (s.end - s.start));
    let ((outer_startup, outer_run), (inner_startup, inner_run)) = (part(&outer, outer_span), part(&inner, inner_span));
    let again = if how.once { 0.0 } else { (pairs.on_keys - inner.rows).max(0.0) };
    let ratio = 1.0 + again / read[1];
    let bare = inner_run * ratio;
    let keeping = inner_run + cpu_operator_cost() * read[1] * ratio;
    let kept = !how.once
        && ((how.may_keep && keeping < bare)
            || (!how.sorted && !how.goes_back)
            || (how.may_keep && how.sorted && stored_bytes(read[1], inner.width) > memory));
    let compare = keys as f64 * cpu_operator_cost();
    let startup = outer_startup + inner_startup + compare * (skipped[0] + skipped[1] * ratio);
    let mut run = outer_run + if kept { keeping } else { bare };
    run += compare * ((read[0] - skipped[0]) + (read[1] - skipped[1]) * ratio);
    run += per_pair(filter) * pairs.on_keys;
    Merged { cost: Cost { startup, total: startup + run }, kept }
}

/// The rows an inner side found for the last values of its parameters, kept by value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Remembered {
    pub input: Input,
}

/// `inner` with a cache in front of it, asked `calls` times for `distinct` values of its parameters
/// (`cost_memoize_rescan`). `memory` is what the cache may take.
pub(crate) fn remembered(inner: Input, calls: f64, distinct: f64, memory: f64) -> Remembered {
    // `ExecEstimateCacheEntryOverheadBytes`: an entry, its key and 16 bytes for each tuple.
    let entry = stored_bytes(inner.rows, inner.width) + 24.0 + 24.0 + 16.0 * inner.rows;
    let fitting = (memory / entry).floor();
    let entries = distinct.min(fitting);
    let evicted = 1.0 - entries / distinct;
    let hits = (((calls - distinct) / calls) * (fitting / distinct.max(fitting))).clamp(0.0, 1.0);
    let mut total = inner.cost.total * (1.0 - hits) + cpu_operator_cost();
    total += cpu_tuple_cost() * evicted + cpu_operator_cost() / 10.0 * evicted * inner.rows;
    total += cpu_tuple_cost() + cpu_operator_cost() * inner.rows;
    let again = Cost { startup: inner.cost.startup * (1.0 - hits) + cpu_tuple_cost(), total };
    let cost = Cost { startup: inner.cost.startup + cpu_tuple_cost(), total: inner.cost.total + cpu_tuple_cost() };
    Remembered { input: Input { cost, again, ..inner } }
}
