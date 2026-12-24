//! Costs of the ways to join two inputs (PG `costsize.c`).
use crate::cost::{CPU_OPERATOR_COST, CPU_TUPLE_COST, SEQ_PAGE_COST};
use crate::plan::{Estimate, JoinType, PlanNode};
use crate::scan_cost::Cost;

/// An input of a join.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Input {
    pub cost: Cost,
    pub rows: f64,
    /// Bytes of a row.
    pub width: f64,
}

impl Input {
    pub fn of(node: &PlanNode) -> Input {
        let Estimate { startup_cost: startup, total_cost: total, rows, width } = node.est;
        Input { cost: Cost { startup, total }, rows: rows.max(1.0), width: f64::from(width) }
    }

    fn run(&self) -> f64 {
        self.cost.total - self.cost.startup
    }

    fn pages(&self) -> f64 {
        const PAGE: f64 = 8192.0;
        (self.rows * (24.0 + (self.width / 8.0).ceil() * 8.0) / PAGE).ceil()
    }
}

fn per_pair(filter: f64) -> f64 {
    CPU_TUPLE_COST + filter * CPU_OPERATOR_COST
}

/// A nested loop that looks the rows for each outer row up in `inner`, whose cost is that of one look-up. `filter`
/// counts the operators evaluated for each pair of rows (`final_cost_nestloop`).
pub(crate) fn looked_up(outer: Input, inner: Input, join: JoinType, filter: f64) -> Cost {
    let startup = outer.cost.startup + inner.cost.startup;
    // Every outer row finds something, and a semijoin stops there, on average half way to the end.
    let read = if matches!(join, JoinType::Semi | JoinType::Anti) { 2.0 / (inner.rows + 1.0) } else { 1.0 };
    let total = startup
        + outer.run()
        + (outer.rows - 1.0).max(0.0) * inner.cost.startup
        + outer.rows * inner.run() * read
        + outer.rows * inner.rows * read * per_pair(filter);
    Cost { startup, total }
}

/// A nested loop over all pairs of rows. The rows of `inner` are kept if `materialized`.
pub(crate) fn nested(outer: Input, inner: Input, filter: f64, materialized: bool) -> Cost {
    let startup = outer.cost.startup + inner.cost.startup;
    let (first, again) = if materialized {
        let kept = CPU_OPERATOR_COST * inner.rows;
        (inner.run() + 2.0 * kept, kept)
    } else {
        (inner.run(), inner.cost.total)
    };
    let pairs = outer.rows * inner.rows * per_pair(filter);
    Cost { startup, total: startup + outer.run() + first + (outer.rows - 1.0).max(0.0) * again + pairs }
}

/// A hash join on `keys` keys that finds `pairs` pairs of rows (`initial_cost_hashjoin`, `final_cost_hashjoin`).
/// `memory` is the size a hash table may have.
pub(crate) fn hashed(outer: Input, inner: Input, keys: usize, pairs: f64, filter: f64, memory: f64) -> Cost {
    let compare = keys as f64 * CPU_OPERATOR_COST;
    let mut startup = outer.cost.startup + inner.cost.total + (compare + CPU_TUPLE_COST) * inner.rows;
    let mut run = outer.run() + compare * outer.rows;
    if inner.rows * (32.0 + (inner.width / 8.0).ceil() * 8.0) > memory {
        startup += SEQ_PAGE_COST * inner.pages();
        run += SEQ_PAGE_COST * (inner.pages() + 2.0 * outer.pages());
    }
    // A bucket holds the rows with one key.
    let bucket = (pairs / outer.rows).round_ties_even().clamp(1.0, inner.rows);
    run += compare * outer.rows * bucket * 0.5 + pairs * per_pair(filter);
    Cost { startup, total: startup + run }
}

/// A merge join on `keys` keys of inputs that are sorted already.
pub(crate) fn merged(left: Input, right: Input, keys: usize, pairs: f64, filter: f64) -> Cost {
    let startup = left.cost.startup + right.cost.startup;
    let compare = keys as f64 * CPU_OPERATOR_COST * (left.rows + right.rows);
    Cost { startup, total: startup + left.run() + right.run() + compare + pairs * per_pair(filter) }
}
