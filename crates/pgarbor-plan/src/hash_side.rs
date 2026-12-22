//! Which input of a hash join is hashed (PG `final_cost_hashjoin`, `estimate_hash_bucket_stats`,
//! `eqjoinsel_inner`): the order of the joined rows follows from it.
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;

use crate::cost::{self, CPU_OPERATOR_COST, CPU_TUPLE_COST};
use crate::join::EquiKey;
use crate::join_cost::Input;
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::PlanNode;
use crate::context::PlannerState;
use crate::relstats::{clamp_rows, RelEstimate};

/// Buckets of a hash table that fits in memory have at most one row on average; the smallest has 1024.
const MIN_BUCKETS: f64 = 1024.0;
/// `STD_FUZZ_FACTOR`: costs that differ by less are the same.
const FUZZ: f64 = 1.01;

/// The join keys of one input, each a stored column.
struct Side<'a> {
    keys: Vec<(RelEstimate<'a>, i16, f64)>,
    /// The input is one table, and an index allows only one row for given values of the keys.
    unique: bool,
}

/// Whether an inner or full join on `keys` should hash its left input instead of the right one. `None` if a key is not
/// a column of a stored table, so that there is nothing to tell the values apart by. `filter` counts the operators
/// evaluated for each pair of rows.
pub(crate) fn hashes_left(
    st: &PlannerState,
    (left, left_node): (&LogicalPlan, &PlanNode),
    (right, right_node): (&LogicalPlan, &PlanNode),
    keys: &[EquiKey],
    filter: f64,
) -> Result<Option<bool>> {
    let Some(l) = side(st, left, keys.iter().map(|k| &k.left))? else { return Ok(None) };
    let Some(r) = side(st, right, keys.iter().map(|k| &k.right))? else { return Ok(None) };
    let matching: f64 = l.keys.iter().zip(&r.keys).map(|((a, x, _), (b, y, _))| a.join_selectivity(*x, b, *y)).product();
    let (l_in, r_in) = (Input::of(left_node), Input::of(right_node));
    let on_right = cost_of(l_in, r_in, &r, matching, filter);
    let on_left = cost_of(r_in, l_in, &l, matching, filter);
    // PG looks at the join that hashes the right input first, and `add_path` keeps it unless the other one is better.
    let ((new_startup, new), (old_startup, old)) = (on_left, on_right);
    Ok(Some(if new > old * FUZZ {
        false
    } else if old > new * FUZZ {
        true
    } else if new_startup > old_startup * FUZZ || old_startup > new_startup * FUZZ {
        // Neither beats the other, and the cheaper total wins in the end.
        new < old
    } else {
        new < old * (1.0 - 1e-10)
    }))
}

/// Startup and total cost of the join that hashes `inner`.
fn cost_of(outer: Input, inner: Input, hashed: &Side, matching: f64, filter: f64) -> (f64, f64) {
    let compare = hashed.keys.len() as f64 * CPU_OPERATOR_COST;
    let startup = outer.cost.startup + inner.cost.total + (compare + CPU_TUPLE_COST) * inner.rows;
    let mut run = outer.cost.total - outer.cost.startup + compare * outer.rows;
    let buckets = inner.rows.max(MIN_BUCKETS).log2().ceil().exp2();
    let bucket = hashed.keys.iter().map(|(rel, column, rows)| rel.bucket_share(*column, *rows, buckets)).fold(1.0, f64::min);
    let pairs = if hashed.unique {
        // A search ends with the first match. PG takes the share of outer rows that have one from the selectivity.
        let matched = (outer.rows * matching).round_ties_even().min(outer.rows);
        let scanned = clamp_rows(inner.rows * bucket * 2.0 / (inner.rows.max(1.0) + 1.0));
        run += compare * matched * scanned * 0.5;
        run += compare * (outer.rows - matched) * clamp_rows(inner.rows / buckets) * 0.05;
        matched
    } else {
        run += compare * outer.rows * clamp_rows(inner.rows * bucket) * 0.5;
        clamp_rows(outer.rows * inner.rows * matching)
    };
    run += (CPU_TUPLE_COST + filter * CPU_OPERATOR_COST) * pairs;
    (startup, startup + run)
}

fn side<'a, 'e>(
    st: &PlannerState<'a>,
    plan: &LogicalPlan,
    keys: impl Iterator<Item = &'e BoundExpr>,
) -> Result<Option<Side<'a>>> {
    let mut found = Vec::new();
    for key in keys {
        let ExprKind::Column(c) = &strip_relabel(key).kind else { return Ok(None) };
        let Some(scan) = scan_of(plan, c.rt_index).filter(|_| c.levels_up == 0 && c.attnum > 0) else { return Ok(None) };
        let (ScanSource::Table { table, .. } | ScanSource::Sample { table, .. }) = &scan.source else { return Ok(None) };
        if st.is_inherit_scan(plan.level, c.rt_index) {
            return Ok(None);
        }
        let Some(rel) = RelEstimate::of(st, table.oid)? else { return Ok(None) };
        found.push((rel, c.attnum, cost::estimate_scan_rows(st, scan)?));
    }
    let one_table = matches!(plan.node, LogicalNode::Scan(_));
    let columns: Vec<i16> = found.iter().map(|(_, column, _)| *column).collect();
    let unique = one_table && found.first().is_some_and(|(rel, ..)| rel.allows_one_row(&columns));
    Ok(Some(Side { keys: found, unique }))
}

/// The scan of the range table entry `rt` below the joins of `plan`.
fn scan_of(plan: &LogicalPlan, rt: u32) -> Option<&LogicalScan> {
    match &plan.node {
        LogicalNode::Scan(scan) => Some(&**scan).filter(|s| s.rt_index == rt),
        LogicalNode::Join(j) => [&j.left, &j.right].into_iter().find(|p| p.rels.contains(&rt)).and_then(|p| scan_of(p, rt)),
        LogicalNode::Filter(f) => scan_of(&f.input, rt),
        _ => None,
    }
}
