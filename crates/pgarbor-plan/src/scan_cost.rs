//! Costs of the ways to read one base table (PG `optimizer/path/costsize.c`, `btcostestimate`), with the
//! default cost constants.
use pgarbor_catalog::model::Index;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::cost::{CPU_INDEX_TUPLE_COST, CPU_OPERATOR_COST, CPU_TUPLE_COST, RANDOM_PAGE_COST};
use crate::index::IndexMatch;
use crate::plan::KeyEq;
use pgarbor_sql::predicate::implied_by;
use crate::relstats::{clamp_rows, RelEstimate, UNKNOWN_ARRAY_LENGTH};

const SEQ_PAGE_COST: f64 = 1.0;
/// `DEFAULT_PAGE_CPU_MULTIPLIER`: operators charged for reading one index page.
const PAGE_CPU: f64 = 50.0;
/// Paths whose costs differ by less than this factor count as equal (`STD_FUZZ_FACTOR`).
const FUZZ: f64 = 1.01;
/// Pages of a small index: the metapage and one leaf.
pub(crate) const SMALL_INDEX_PAGES: f64 = 2.0;
/// Tuples assumed on an inner btree page, for the height of the tree.
const FANOUT: f64 = 250.0;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Cost {
    pub startup: f64,
    pub total: f64,
}

impl Cost {
    /// Whether this path replaces `old`, which was found first (`add_path`): it is clearly cheaper, or as
    /// cheap and clearly sooner with the first row, or no worse in both by any margin.
    pub fn replaces(self, old: Cost) -> bool {
        // PostgreSQL's second look at paths that count as equal.
        const EXACT: f64 = 1.000_000_000_1;
        let clearly = |a: f64, b: f64, by: f64| b > a * by;
        if clearly(self.total, old.total, FUZZ) || clearly(old.total, self.total, FUZZ) {
            return self.total < old.total;
        }
        if clearly(self.startup, old.startup, FUZZ) || clearly(old.startup, self.startup, FUZZ) {
            return self.startup < old.startup;
        }
        match (clearly(self.total, old.total, EXACT), clearly(old.total, self.total, EXACT)) {
            (true, _) => !clearly(old.startup, self.startup, EXACT),
            (_, true) => false,
            _ => clearly(self.startup, old.startup, EXACT),
        }
    }

    /// With the rows sorted afterwards (`cost_tuplesort`, in memory).
    pub fn sorted(self, rows: f64) -> Cost {
        let rows = rows.max(2.0);
        let startup = self.total + 2.0 * CPU_OPERATOR_COST * rows * rows.log2();
        Cost { startup, total: startup + CPU_OPERATOR_COST * rows }
    }
}

/// Whether grouping `rows` rows into `groups` groups on `keys` keys sorts them first rather than hashing
/// them (`cost_agg`, `add_path`). `transitions` counts the operators the aggregates evaluate per row.
/// The sorted groups come out in a useful order, so they win unless hashing is clearly cheaper.
pub(crate) fn sorts_to_group(input: Cost, rows: f64, groups: f64, keys: usize, transitions: f64) -> bool {
    let per_row = CPU_OPERATOR_COST * (keys as f64 + transitions) * rows;
    let emit = CPU_TUPLE_COST * groups;
    let sorted = input.sorted(rows);
    let sorted = Cost { startup: sorted.startup, total: sorted.total + per_row + emit };
    let hashed = Cost { startup: input.total + per_row, total: input.total + per_row + emit };
    sorted.total < hashed.total || (sorted.total <= hashed.total * FUZZ && sorted.startup <= hashed.startup * FUZZ)
}

/// Search of a btree index, without the table rows it leads to.
pub(crate) struct IndexSearch {
    pub cost: Cost,
    /// Rows of the table the search finds.
    pub rows: f64,
    correlation: f64,
}

/// Operator evaluations per row (`cost_qual_eval`).
pub(crate) fn operators(e: &BoundExpr) -> f64 {
    match &e.kind {
        ExprKind::Op(o) => 1.0 + o.args.iter().map(operators).sum::<f64>(),
        ExprKind::FuncCall(f) => 1.0 + f.args.iter().map(operators).sum::<f64>(),
        ExprKind::Bool(b) => b.args.iter().map(operators).sum(),
        ExprKind::ScalarArrayOp(s) => array_length(&s.right) * 0.5 + operators(&s.left),
        _ => 0.0,
    }
}

fn array_length(e: &BoundExpr) -> f64 {
    match &e.kind {
        ExprKind::Array(a) => a.elements.len() as f64,
        ExprKind::Const(pgarbor_types::Datum::Array(a)) => a.items.len() as f64,
        _ => UNKNOWN_ARRAY_LENGTH,
    }
}

fn row_cost<'q>(quals: impl IntoIterator<Item = &'q BoundExpr>) -> f64 {
    CPU_TUPLE_COST + quals.into_iter().map(operators).sum::<f64>() * CPU_OPERATOR_COST
}

pub(crate) fn sequential(rel: &RelEstimate, quals: &[BoundExpr]) -> Cost {
    Cost { startup: 0.0, total: rel.pages * SEQ_PAGE_COST + rel.tuples * row_cost(quals) }
}

/// `btcostestimate`. `m` is `None` for a scan of the whole index.
pub(crate) fn btree_search(rel: &RelEstimate, idx: &Index, predicate: &[BoundExpr], m: Option<&IndexMatch>) -> IndexSearch {
    let predicate_sel = if predicate.is_empty() { 1.0 } else { rel.conjunction(predicate) };
    let (pages, tuples) = rel.index_size(idx, predicate_sel);
    let consumed: &[BoundExpr] = m.map_or(&[], |m| &m.consumed);
    let searches: f64 = m.map_or(1.0, |m| {
        m.eq.iter().map(|k| if let KeyEq::AnyOf(a) = k { array_length(a).max(1.0) } else { 1.0 }).product()
    });
    let rows = if m.is_some_and(|m| m.unique_point) {
        1.0
    } else {
        // `add_predicate_to_index_quals`: what the scan's conditions imply narrows nothing further.
        let mut quals: Vec<BoundExpr> =
            predicate.iter().filter(|p| !implied_by(consumed, p)).cloned().collect();
        quals.extend_from_slice(consumed);
        clamp_rows(rel.tuples * rel.conjunction(&quals))
    };
    let entries = clamp_rows(rows / searches);
    let read = if pages > 1.0 && tuples > 1.0 { (entries * pages / tuples).ceil() } else { 1.0 };
    // Repeated searches find some of their pages in the cache.
    let read = if searches > 1.0 { fetched(read * searches, pages) } else { read };
    let conditions = consumed.len() as f64;
    let height = if pages > SMALL_INDEX_PAGES { (pages.ln() / FANOUT.ln()).ceil() } else { 0.0 };
    let comparisons = if tuples > 1.0 { tuples.log2().ceil() } else { 0.0 };
    let descent = (comparisons + (height + 1.0) * PAGE_CPU) * CPU_OPERATOR_COST;
    let total = read * RANDOM_PAGE_COST
        + entries * searches * (CPU_INDEX_TUPLE_COST + conditions * CPU_OPERATOR_COST)
        + descent * searches;
    let correlation = match idx.key_columns() {
        [k, rest @ ..] => {
            let c = k.column.map_or(0.0, |a| rel.correlation(a));
            // Further columns blur the order; its direction does not matter to the cost.
            if rest.is_empty() { c } else { c * 0.75 }
        }
        [] => 0.0,
    };
    IndexSearch { cost: Cost { startup: descent, total }, rows, correlation }
}

/// Distinct pages read when fetching `tuples` random rows of `pages` pages that fit in the cache
/// (`index_pages_fetched`).
fn fetched(tuples: f64, pages: f64) -> f64 {
    let pages = pages.max(1.0);
    (2.0 * pages * tuples / (2.0 * pages + tuples)).min(pages).ceil()
}

/// `cost_index`: fetching each row as its entry is read. `filter` are the conditions the index leaves over.
/// An index-only scan (`only`) skips the pages VACUUM found to hold nothing but visible rows.
pub(crate) fn index_scan<'q>(
    rel: &RelEstimate,
    search: &IndexSearch,
    filter: impl IntoIterator<Item = &'q BoundExpr>,
    only: bool,
) -> Cost {
    let visited = |pages: f64| if only { (pages * (1.0 - rel.visible)).ceil() } else { pages };
    let scattered = visited(fetched(search.rows, rel.pages)) * RANDOM_PAGE_COST;
    let share = if rel.tuples > 0.0 { search.rows / rel.tuples } else { 1.0 };
    let clustered = match visited((share * rel.pages).ceil()) {
        p if p > 1.0 => RANDOM_PAGE_COST + (p - 1.0) * SEQ_PAGE_COST,
        p if p > 0.0 => RANDOM_PAGE_COST,
        _ => 0.0,
    };
    let io = scattered + search.correlation * search.correlation * (clustered - scattered);
    Cost { startup: search.cost.startup, total: search.cost.total + io + search.rows * row_cost(filter) }
}

/// `cost_bitmap_heap_scan`: the whole search first, then the pages in order. `quals` are all conditions.
pub(crate) fn bitmap_scan(rel: &RelEstimate, search: &IndexSearch, quals: &[BoundExpr]) -> Cost {
    let startup = search.cost.total + 0.1 * CPU_OPERATOR_COST * search.rows;
    let pages = rel.pages.max(1.0);
    let read = fetched(search.rows, pages);
    let per_page = if read >= 2.0 {
        RANDOM_PAGE_COST - (RANDOM_PAGE_COST - SEQ_PAGE_COST) * (read / pages).sqrt()
    } else {
        RANDOM_PAGE_COST
    };
    Cost { startup, total: startup + read * per_page + search.rows * row_cost(quals) }
}
