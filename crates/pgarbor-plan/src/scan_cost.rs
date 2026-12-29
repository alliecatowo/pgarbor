//! Costs of the ways to read one base table (PG `optimizer/path/costsize.c`, `btcostestimate`), with the
//! default cost constants.
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::{Index, IndexMethod};
use pgarbor_sql::ir::{BoundExpr, ExprKind, SubLinkKind};
use pgarbor_sql::predicate::implied_by;

use crate::cost::{cpu_index_tuple_cost, cpu_operator_cost, cpu_tuple_cost, effective_cache_size, random_page_cost, seq_page_cost};
use crate::index::IndexMatch;
use crate::plan::{SubPlanDef, TidSearch, TidTest};
use crate::relstats::{clamp_rows, RelEstimate, DEFAULT_RANGE_INEQ_SEL, UNKNOWN_ARRAY_LENGTH};

/// `DEFAULT_PAGE_CPU_MULTIPLIER`: operators charged for reading one index page.
const PAGE_CPU: f64 = 50.0;
/// Paths whose costs differ by less than this factor count as equal (`STD_FUZZ_FACTOR`).
pub(crate) const FUZZ: f64 = 1.01;
/// Pages of a small index: the metapage and one leaf.
pub(crate) const SMALL_INDEX_PAGES: f64 = 2.0;
/// Tuples assumed on an inner btree page, for the height of the tree.
const FANOUT: f64 = 250.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Cost {
    pub startup: f64,
    pub total: f64,
}

/// What a sort has to do.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SortSize {
    pub rows: f64,
    /// Bytes of a row.
    pub width: f64,
    /// Only so many of the first rows are needed.
    pub kept: Option<f64>,
    /// `work_mem` in bytes.
    pub memory: f64,
}

impl SortSize {
}

impl Cost {
    /// With the rows sorted afterwards (`cost_sort`).
    pub fn sorted(self, size: SortSize) -> Cost {
        let sort = Cost::of_sort(size);
        Cost { startup: self.total + sort.startup, total: self.total + sort.total }
    }

    /// With the rows sorted afterwards that are equal on keys by which they are sorted already, in `groups` batches
    /// (`cost_incremental_sort`).
    pub fn sorted_by_groups(self, size: SortSize, groups: f64) -> Cost {
        let rows = size.rows.max(2.0);
        let groups = groups.clamp(1.0, rows);
        let read = (self.total - self.startup) / groups;
        let sort = Cost::of_sort(SortSize { rows: rows / groups, ..size });
        let startup = sort.startup + self.startup + read;
        let run = (sort.total - sort.startup) + (sort.total + read) * (groups - 1.0);
        // Rows are copied and compared to find the end of a batch, and the sort is set up anew for each.
        Cost { startup, total: startup + run + cpu_tuple_cost() * rows + 2.0 * cpu_tuple_cost() * groups }
    }

    /// `cost_tuplesort`.
    fn of_sort(size: SortSize) -> Cost {
        const PAGE: f64 = 8192.0;
        let rows = size.rows.max(2.0);
        let bytes = |rows: f64| rows * (24.0 + (size.width / 8.0).ceil() * 8.0);
        let kept = size.kept.filter(|k| *k > 0.0 && *k < rows).unwrap_or(rows);
        let compared = if bytes(kept) > size.memory {
            let pages = (bytes(rows) / PAGE).ceil();
            let runs = bytes(rows) / size.memory;
            // Tapes that are merged at a time, with their buffers.
            let order = (size.memory / (2.0 * PAGE + 32.0 * PAGE)).floor().clamp(6.0, 500.0);
            let passes = if runs > order { (runs.ln() / order.ln()).ceil() } else { 1.0 };
            let io = 2.0 * pages * passes * (0.75 * seq_page_cost() + 0.25 * random_page_cost());
            2.0 * cpu_operator_cost() * rows * rows.log2() + io
        } else if rows > 2.0 * kept || bytes(rows) > size.memory {
            2.0 * cpu_operator_cost() * rows * (2.0 * kept).log2()
        } else {
            2.0 * cpu_operator_cost() * rows * rows.log2()
        };
        Cost { startup: compared, total: compared + cpu_operator_cost() * rows }
    }

    /// With the sorted rows grouped on `keys` keys (`cost_agg`, or `cost_group` without aggregates).
    pub fn grouped(self, rows: f64, groups: f64, keys: usize, transitions: f64, aggregates: bool) -> Cost {
        let per_row = cpu_operator_cost() * (keys as f64 + transitions) * rows;
        let emit = if aggregates { cpu_tuple_cost() * groups } else { 0.0 };
        Cost { startup: self.startup, total: self.total + per_row + emit }
    }

    /// With the rows hashed into groups (`cost_agg`).
    pub fn hashed(self, rows: f64, groups: f64, keys: usize, transitions: f64) -> Cost {
        let startup = self.total + cpu_operator_cost() * (keys as f64 + transitions) * rows;
        Cost { startup, total: startup + cpu_tuple_cost() * groups }
    }

    /// Of the first part `fraction` of the rows.
    pub fn part(self, fraction: f64) -> f64 {
        self.startup + fraction * (self.total - self.startup)
    }

    /// With the part of the `rows` rows written out for which `groups` groups leave no room in `memory` bytes (`cost_agg`).
    /// The table keeps `states` transition values for each.
    pub fn spilled(self, rows: f64, width: f64, groups: f64, states: usize, memory: f64) -> Cost {
        const PAGE: f64 = 8192.0;
        // An entry of the table, the tuple with the keys and the states (`hash_agg_entry_size`). At least 4 partitions are
        // written, each through a buffer of a page (`hash_agg_set_limits`).
        let aligned = |bytes: f64| (bytes / 8.0).ceil() * 8.0;
        let entry = 16.0 + aligned(16.0 + width) + 8.0 * states as f64;
        let within = |partitions: f64| {
            let buffers = (partitions + 1.0) * PAGE;
            if memory > 4.0 * buffers { memory - buffers } else { memory * 0.75 }
        };
        if groups * entry <= memory {
            return self;
        }
        let partitions = (1.0 + 1.5 * groups * entry / memory).min(memory * 0.25 / PAGE - 1.0).clamp(4.0, 1024.0).floor().log2().ceil().exp2();
        let limit = within(partitions);
        let batches = (groups * entry / limit).max(groups / (limit / entry).max(1.0)).ceil().max(1.0);
        let depth = (batches.ln() / partitions.max(2.0).ln()).ceil();
        let pages = rows * (24.0 + aligned(width)) / PAGE * depth;
        let written = pages * 2.0 * random_page_cost() + depth * rows * 2.0 * cpu_tuple_cost();
        Cost { startup: self.startup + written, total: self.total + written + pages * 2.0 * seq_page_cost() }
    }
}

/// Search of a btree index, without the table rows it leads to.
pub(crate) struct IndexSearch {
    pub cost: Cost,
    /// Rows of the table the search finds.
    pub rows: f64,
    /// Share of the rows of the table that is.
    pub selectivity: f64,
    correlation: f64,
    /// Pages of the index that are read (`numIndexPages`).
    pub pages: f64,
}

/// What a scan that several workers share goes by (`cost_seqscan` and `cost_index` with a partial path).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shared {
    /// Pages of the table, and of the index, that are read. Those of the table do not count for a scan of the index only.
    pub heap_pages: Option<f64>,
    pub index_pages: Option<f64>,
    /// The part of the cost that each worker has only a share of.
    pub cpu: f64,
}

pub(crate) fn array_length(e: &BoundExpr) -> f64 {
    match &e.kind {
        ExprKind::Array(a) => a.elements.len() as f64,
        ExprKind::Const(pgarbor_types::Datum::Array(a)) => a.items.len() as f64,
        _ => UNKNOWN_ARRAY_LENGTH,
    }
}

fn row_cost<'q>(rel: &RelEstimate, quals: impl IntoIterator<Item = &'q BoundExpr>) -> f64 {
    cpu_tuple_cost() + quals.into_iter().map(|q| rel.per_row(q)).sum::<f64>() * cpu_operator_cost()
}

/// Per-row cost of evaluating non-initplan `SubPlan` nodes in `quals` (PG `cost_subplan` in `costsize.c`).
/// `RelEstimate::per_row` calls `qual_order::per_row` without `subplans`, so scan path selection adds this
/// separately for `SeqScan`, `IndexScan`, `Direct`, `BitmapHeapScan`, and `TidScan`.
pub(crate) fn subplan_eval_cost<'q>(subplans: &[SubPlanDef], quals: impl IntoIterator<Item = &'q BoundExpr>) -> f64 {
    if subplans.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for q in quals {
        q.walk(&mut |n| {
            if let ExprKind::SubPlan(sub) = &n.kind {
                if let Some(def) = subplans.get(sub.plan_id as usize).filter(|d| !d.is_initplan) {
                    if sub.use_hash {
                        total += sub.ops.len() as f64 * cpu_operator_cost();
                    } else {
                        let run = (def.plan.est.total_cost - def.plan.est.startup_cost).max(0.0);
                        let per_call = match sub.kind {
                            SubLinkKind::Exists => run / clamp_rows(def.plan.est.rows),
                            SubLinkKind::Any | SubLinkKind::All => {
                                0.5 * run + 0.5 * def.plan.est.rows * cpu_operator_cost()
                            }
                            _ => run,
                        };
                        total += def.plan.est.startup_cost + per_call;
                    }
                }
            }
            true
        });
    }
    total
}

pub(crate) fn sequential(rel: &RelEstimate, quals: &[BoundExpr]) -> Cost {
    Cost { startup: 0.0, total: rel.pages * seq_page_cost() + rel.tuples * row_cost(rel, quals) }
}

/// `cost_tidscan` and `cost_tidrangescan`: a page per row looked up, or the pages of the range in order.
pub(crate) fn tid_scan(rel: &RelEstimate, tid: &TidSearch, quals: &[BoundExpr]) -> Cost {
    let test = tid.conds.iter().map(|q| rel.per_row(q)).sum::<f64>() * cpu_operator_cost();
    let (io, rows) = if tid.is_range() {
        let share = rel.conjunction(&tid.conds);
        let pages = (share * rel.pages).ceil().max(1.0);
        (random_page_cost() + (pages - 1.0) * seq_page_cost(), share * rel.tuples)
    } else {
        let found = |t: &TidTest| if let TidTest::AnyOf(values) = t { array_length(values) } else { 1.0 };
        let rows = tid.tests.iter().map(found).sum::<f64>();
        (rows * random_page_cost(), rows)
    };
    Cost { startup: test, total: test + io + rows * (row_cost(rel, quals) - test) }
}

/// How many of the conditions of `m` bound the entries that are read, and how often the tree is descended (the boundary
/// quals of `btcostestimate`). Conditions behind a column without an equality only do if the scan can skip from one
/// value of that column to the next.
fn boundary(rel: &RelEstimate, idx: &Index, predicate: &[BoundExpr], m: &IndexMatch, pages: f64) -> (usize, f64) {
    let mut searches = 1.0;
    // The column whose conditions are being read, where they start, and whether one is an equality.
    let (mut column, mut start, mut equal, mut found_row_compare) = (0, 0, false, false);
    for (i, (cond, &at)) in m.conds.iter().zip(&m.columns).enumerate() {
        if at != column {
            // PG `btcostestimate`: skip arrays cannot be added after a RowCompare input qual.
            if found_row_compare {
                return (i, searches);
            }
            let before = searches;
            let mut skipped: &[BoundExpr] = &m.conds[start..i];
            if equal {
                column += 1;
                skipped = &[];
            }
            while column < at {
                let key = idx.key_columns().get(column).and_then(|k| k.column);
                let Some(mut values) = key.and_then(|attnum| rel.known_distinct(attnum)) else { return (i, before) };
                if skipped.is_empty() {
                    // Finding the first value takes a search too.
                    values += 1.0;
                } else {
                    let within = with_predicate(predicate, skipped);
                    let share = rel.conjunction(&within);
                    if share < DEFAULT_RANGE_INEQ_SEL {
                        return (i, before);
                    }
                    values = (values * share).round_ties_even().max(1.0);
                }
                searches *= values;
                if searches > pages {
                    return (i, before);
                }
                column += 1;
                skipped = &[];
            }
            (start, equal) = (i, false);
        }
        match &cond.kind {
            ExprKind::ScalarArrayOp(s) => {
                equal |= s.op.name == "=";
                let alen = array_length(&s.right);
                if alen > 1.0 {
                    searches *= alen;
                }
            }
            ExprKind::RowCompare(_) => found_row_compare = true,
            ExprKind::NullTest(t) => equal |= t.is_null,
            ExprKind::Op(o) => equal |= o.op.name == "=",
            _ => {}
        }
    }
    (m.conds.len(), searches)
}

/// PG `add_predicate_to_index_quals`: the parts of a partial index's predicate that the conditions do not imply,
/// and the conditions. What the predicate already says does not narrow the search further.
fn with_predicate(predicate: &[BoundExpr], conds: &[BoundExpr]) -> Vec<BoundExpr> {
    let mut quals: Vec<BoundExpr> = predicate.iter().filter(|p| !implied_by(conds, p)).cloned().collect();
    quals.extend_from_slice(conds);
    quals
}

/// `btcostestimate`. `m` is `None` for a scan of the whole index.
pub(crate) fn btree_search(rel: &RelEstimate, idx: &Index, predicate: &[BoundExpr], m: Option<&IndexMatch>) -> IndexSearch {
    let predicate_sel = if predicate.is_empty() { 1.0 } else { rel.conjunction(predicate) };
    let (pages, tuples) = rel.index_size(idx, predicate_sel);
    let conds: &[BoundExpr] = m.map_or(&[], |m| &m.conds);
    let (bounding, searches) = m.map_or((0, 1.0), |m| boundary(rel, idx, predicate, m, pages));
    // Descents to nearby pages are combined.
    let searches = searches.min((pages / 3.0).ceil()).max(1.0);
    let unique = m.is_some_and(|m| m.unique_point);
    let share = |conds: &[BoundExpr]| rel.conjunction(&with_predicate(predicate, conds));
    let selectivity = if unique { 1.0 / rel.tuples.max(1.0) } else { share(conds) };
    let rows = clamp_rows(rel.tuples * selectivity);
    let entries = if unique { 1.0 } else { clamp_rows(rel.tuples * share(&conds[..bounding]) / searches).min(tuples.max(1.0)) };
    let read = if pages > 1.0 && tuples > 1.0 { (entries * pages / tuples).ceil() } else { 1.0 };
    // Repeated searches find some of their pages in the cache.
    let read = cached(read * searches, pages, searches, rel.loops);
    let conditions = conds.len() as f64;
    let height = if pages > SMALL_INDEX_PAGES { (pages.ln() / FANOUT.ln()).ceil() } else { 0.0 };
    let comparisons = if tuples > 1.0 { tuples.log2().ceil() } else { 0.0 };
    let descent = (comparisons + (height + 1.0) * PAGE_CPU) * cpu_operator_cost();
    let total = read * random_page_cost()
        + entries * searches * (cpu_index_tuple_cost() + conditions * cpu_operator_cost())
        + descent * searches;
    let correlation = match idx.key_columns() {
        [k, rest @ ..] => {
            let c = k.column.map_or(0.0, |a| rel.correlation(a));
            // Further columns blur the order; its direction does not matter to the cost.
            if rest.is_empty() { c } else { c * 0.75 }
        }
        [] => 0.0,
    };
    IndexSearch { cost: Cost { startup: descent, total }, rows, selectivity, correlation, pages: read }
}

/// `gistcostestimate` and `spgcostestimate`: `genericcostestimate` (the index pages of the rows found,
/// the index tuples CPU cost) plus one descent of the tree. `quals` counts the index conditions and
/// `distances` the ordering operators. Arguments other than the indexed column are constants here,
/// so their evaluation costs nothing.
fn tree_search(rel: &RelEstimate, pages: f64, tuples: f64, selectivity: f64, quals_and_orders: usize) -> IndexSearch {
    let rows = (selectivity * rel.tuples).round_ties_even().min(tuples).max(1.0);
    let index_pages = if pages > 1.0 && tuples > 1.0 { (rows * pages / tuples).ceil() } else { 1.0 };
    let loops = rel.loops;
    let page_io = if loops > 1.0 {
        fetched(index_pages * loops, pages) * random_page_cost() / loops
    } else {
        index_pages * random_page_cost()
    };
    let qual_op_cost = cpu_operator_cost() * quals_and_orders as f64;
    let mut startup = 0.0;
    let mut total = page_io + rows * (cpu_index_tuple_cost() + qual_op_cost);
    if tuples > 1.0 {
        let descent = tuples.ln().ceil() * cpu_operator_cost();
        startup += descent;
        total += descent;
    }
    let height = if pages > 1.0 { (pages.ln() / 100f64.ln()).floor() } else { 0.0 };
    let descent = (height + 1.0) * PAGE_CPU * cpu_operator_cost();
    startup += descent;
    total += descent;
    IndexSearch { cost: Cost { startup, total }, rows, selectivity, correlation: 0.0, pages: index_pages }
}

/// Search of an index of another method than btree for the rows that pass `conds` (`gincostestimate`,
/// `gistcostestimate`, `spgcostestimate`, `hashcostestimate`, `brincostestimate`).
/// `distances` counts the ordering operators evaluated per entry.
pub(crate) fn method_search(
    rel: &RelEstimate,
    idx: &Index,
    predicate: &[BoundExpr],
    conds: &[BoundExpr],
    distances: usize,
) -> IndexSearch {
    let predicate_sel = if predicate.is_empty() { 1.0 } else { rel.conjunction(predicate) };
    // `brincostestimate` alone goes by the conditions only.
    let selectivity = if idx.method == IndexMethod::Brin {
        rel.conjunction(conds)
    } else {
        rel.conjunction(&with_predicate(predicate, conds))
    };
    let (pages, tuples) = rel.index_size(idx, predicate_sel);
    let test = (conds.len() + distances) as f64 * cpu_operator_cost();
    let searches: f64 = conds
        .iter()
        .map(|c| if let ExprKind::ScalarArrayOp(s) = &c.kind { array_length(&s.right).max(1.0) } else { 1.0 })
        .product();
    let of = |cost: Cost, selectivity: f64| IndexSearch { cost, rows: clamp_rows(rel.tuples * selectivity), selectivity, correlation: 0.0, pages };
    match idx.method {
        IndexMethod::Brin => {
            let per_range = index_am::int_option(&idx.options, "pages_per_range", 128).max(1) as f64;
            let ranges = (rel.pages / per_range).ceil().max(1.0);
            let correlation = idx.key_columns().iter().filter_map(|k| k.column).map(|a| rel.correlation(a).abs()).fold(0.0, f64::max);
            let least = (ranges * selectivity).ceil();
            let read = if correlation < 1.0e-10 { ranges } else { (least / correlation).min(ranges) };
            // Pages of the range map after its first one.
            let map_pages = (ranges / 1360.0).floor();
            let startup = seq_page_cost() * map_pages;
            let total = startup + random_page_cost() * (pages - map_pages).max(0.0) + 0.1 * cpu_operator_cost() * read * per_range;
            of(Cost { startup, total }, read / ranges)
        }
        IndexMethod::Gin => {
            let entries_of = |c: &BoundExpr| match &c.kind {
                ExprKind::Op(o) => o.args.last().map_or(1.0, |v| if is_array(v) { array_length(v).max(1.0) } else { 1.0 }),
                _ => 1.0,
            };
            let searched: f64 = conds.iter().map(entries_of).sum();
            let pages = pages.max(10.0);
            let entry_pages = (pages * 0.9).floor();
            let data_pages = pages - entry_pages;
            let entries = (entry_pages * 100.0).max(1.0);
            let page_cpu = PAGE_CPU * cpu_operator_cost();
            let descent = entries.log2().ceil() * cpu_operator_cost() * searched;
            let read = (searched * entry_pages.powf(0.15).round_ties_even()).ceil();
            let from_disk = cached(read, entry_pages, 1.0, rel.loops);
            let startup = descent + from_disk * random_page_cost() + read * page_cpu;
            let by_entries = (data_pages * searched / entries).ceil();
            let by_rows = (selectivity * (tuples / (8192.0 / 3.0))).ceil();
            let total = startup
                + descent
                + (searched + read) * page_cpu
                + cached(by_entries.max(by_rows), data_pages, 1.0, rel.loops) * random_page_cost()
                + by_entries.max(by_rows) * page_cpu
                + tuples * selectivity * cpu_index_tuple_cost();
            of(Cost { startup, total: total * searches }, selectivity)
        }
        IndexMethod::Gist | IndexMethod::SpGist => tree_search(rel, pages, tuples, selectivity, conds.len() + distances),
        _ => {
            let entries = clamp_rows(rel.tuples * selectivity / searches).min(tuples.max(1.0));
            let read = if pages > 1.0 && tuples > 1.0 { (entries * pages / tuples).ceil() } else { 1.0 };
            let read = cached(read * searches, pages, searches, rel.loops);
            let descent = if idx.method == IndexMethod::Hash {
                0.0
            } else {
                let height = if pages > 1.0 { (pages.ln() / 100f64.ln()).floor() } else { 0.0 };
                let comparisons = if tuples > 1.0 { tuples.log2().ceil() } else { 0.0 };
                (comparisons + (height + 1.0) * PAGE_CPU) * cpu_operator_cost()
            };
            let total = read * random_page_cost() + entries * searches * (cpu_index_tuple_cost() + test) + descent * searches;
            of(Cost { startup: descent, total }, selectivity)
        }
    }
}

fn is_array(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::Array(_) | ExprKind::Const(pgarbor_types::Datum::Array(_)))
}

/// Distinct pages read when fetching `tuples` random rows of `pages` pages that fit in the cache
/// (`index_pages_fetched`).
fn fetched(tuples: f64, pages: f64) -> f64 {
    let pages = pages.max(1.0);
    let b = effective_cache_size();
    if b == crate::context::CostParams::DEFAULT.effective_cache_size || pages <= b {
        (2.0 * pages * tuples / (2.0 * pages + tuples)).min(pages).ceil()
    } else {
        // PG `costsize.c::index_pages_fetched` Mackert-Lohman formula when table exceeds cache.
        let lim = (2.0 * pages * b) / (2.0 * pages - b);
        let est = if tuples <= lim {
            (2.0 * pages * tuples) / (2.0 * pages + tuples)
        } else {
            b + (tuples - lim) * (pages - b) / pages
        };
        est.ceil()
    }
}

/// The share of one of `loops` equal rounds in the pages they all read. A round makes `searches` searches, which read
/// `read` of the `pages` pages; repeated searches find some of them in the cache.
fn cached(read: f64, pages: f64, searches: f64, loops: f64) -> f64 {
    if searches * loops > 1.0 { fetched(read * loops, pages) / loops } else { read }
}

/// The shares of a sequential scan.
pub(crate) fn shared_sequential(rel: &RelEstimate, quals: &[BoundExpr]) -> Shared {
    Shared { heap_pages: Some(rel.pages), index_pages: None, cpu: rel.tuples * row_cost(rel, quals) }
}

/// The shares of an index scan ([`index_scan`]), which is not repeated.
pub(crate) fn shared_index_scan<'q>(rel: &RelEstimate, search: &IndexSearch, filter: impl IntoIterator<Item = &'q BoundExpr>, only: bool) -> Shared {
    let heap_pages = (!only).then(|| fetched(search.rows, rel.pages));
    Shared { heap_pages, index_pages: Some(search.pages), cpu: search.rows * row_cost(rel, filter) }
}

/// The shares of a bitmap heap scan ([`bitmap_scan`]), which is not repeated.
pub(crate) fn shared_bitmap(rel: &RelEstimate, selectivity: f64, quals: &[BoundExpr]) -> Shared {
    let rows = clamp_rows(rel.tuples * selectivity);
    let pages = fetched(rows, rel.pages.max(1.0));
    Shared { heap_pages: Some(pages), index_pages: None, cpu: rows * row_cost(rel, quals) }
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
    let loops = rel.loops;
    let scattered = visited(fetched(search.rows * loops, rel.pages)) * random_page_cost() / loops;
    let share = if rel.tuples > 0.0 { search.rows / rel.tuples } else { 1.0 };
    let clustered = match visited((share * rel.pages).ceil()) {
        p if loops > 1.0 => visited(fetched(p * loops, rel.pages)) * random_page_cost() / loops,
        p if p > 1.0 => random_page_cost() + (p - 1.0) * seq_page_cost(),
        p if p > 0.0 => random_page_cost(),
        _ => 0.0,
    };
    let io = scattered + search.correlation * search.correlation * (clustered - scattered);
    Cost { startup: search.cost.startup, total: search.cost.total + io + search.rows * row_cost(rel, filter) }
}

/// `cost_bitmap_heap_scan`: the whole bitmap first, which costs `startup` and has the share `selectivity` of the rows,
/// then the pages in order. `quals` are all conditions.
pub(crate) fn bitmap_scan(rel: &RelEstimate, startup: f64, selectivity: f64, quals: &[BoundExpr]) -> Cost {
    let pages = rel.pages.max(1.0);
    let rows = clamp_rows(rel.tuples * selectivity);
    let read = fetched(rows * rel.loops, pages) / rel.loops;
    let per_page = if read >= 2.0 {
        random_page_cost() - (random_page_cost() - seq_page_cost()) * (read / pages).sqrt()
    } else {
        random_page_cost()
    };
    Cost { startup, total: startup + read * per_page + rows * row_cost(rel, quals) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Estimate, NodeKind, OutCol, PlanNode, SeqScan, TableRef};
    use pgarbor_sql::ir::{ArrayExpr, OpExpr, OpRef, RowCompare, RowCompareKind, ScalarArrayOp, SubPlanRef};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::{oids, TypeId};

    fn dummy_subplan(kind: SubLinkKind, startup: f64, total: f64, rows: f64, is_initplan: bool, use_hash: bool) -> (SubPlanDef, BoundExpr) {
        let node = PlanNode {
            kind: NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid: 16384,
                    schema: "public".into(),
                    name: "t".into(),
                    alias: "t".into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            est: Estimate { startup_cost: startup, total_cost: total, rows, width: 4 },
            props: Vec::new(), hints: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            level: 0,
        };
        let def = SubPlanDef {
            id: 0,
            plan_num: 0,
            kind,
            plan: node,
            n_params: 0,
            is_initplan,
            volatility: Volatility::Immutable,
        };
        let expr = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind,
                test: None,
                ops: if use_hash {
                    vec![OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }]
                } else {
                    Vec::new()
                },
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        (def, expr)
    }

    #[test]
    fn subplan_eval_cost_matches_pg_exists_and_skips_initplan() {
        let (def, expr) = dummy_subplan(SubLinkKind::Exists, 0.0, 2.25, 2.0, false, false);
        let cost = subplan_eval_cost(&[def], [&expr]);
        assert!((cost - 1.125).abs() < 1e-12, "got {cost}");

        let (init_def, init_expr) = dummy_subplan(SubLinkKind::Exists, 0.0, 2.25, 2.0, true, false);
        assert_eq!(subplan_eval_cost(&[init_def], [&init_expr]), 0.0);

        let (any_def, any_expr) = dummy_subplan(SubLinkKind::Any, 0.0, 10.0, 100.0, false, false);
        let any_cost = subplan_eval_cost(&[any_def], [&any_expr]);
        assert!((any_cost - (5.0 + 50.0 * cpu_operator_cost())).abs() < 1e-12, "got {any_cost}");

        let (hash_def, hash_expr) = dummy_subplan(SubLinkKind::Any, 0.0, 10.0, 100.0, false, true);
        assert!((subplan_eval_cost(&[hash_def], [&hash_expr]) - cpu_operator_cost()).abs() < 1e-12);
    }

    #[test]
    fn boundary_stops_after_row_compare_and_handles_non_eq_saop() -> pgarbor_common::Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let idx = pgarbor_catalog::model::Index {
            oid: 20001,
            name: "idx_ab".into(),
            namespace: 2200,
            table: 20000,
            owner: 10,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: vec![
                pgarbor_catalog::model::IndexKey {
                    column: Some(1),
                    expr: None,
                    name: "a".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    entry_collation: 0,
                    opclass: 1978,
                    opclass_options: Vec::new(),
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                },
                pgarbor_catalog::model::IndexKey {
                    column: Some(2),
                    expr: None,
                    name: "b".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    entry_collation: 0,
                    opclass: 1978,
                    opclass_options: Vec::new(),
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                },
            ],
            n_key_columns: 2,
            unique: false,
            nulls_not_distinct: false,
            primary: false,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: pgarbor_catalog::model::IndexState::Ready,
            replident: false,
            predicate: None,
            constraint: None,
            options: Vec::new(),
            persistence: pgarbor_catalog::model::relation::Persistence::Permanent,
            parent: 0,
            tablespace: 0,
            filenode: 0,
            citext_by_ctype: false,
            checked_with: 0,
            keys_by_opclass: true,
        };
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = crate::context::PlannerState::new(&ctx);
        let rel = RelEstimate::of_catalog(
            &st,
            20000,
            Box::leak(Box::new({
                let mut s = pgarbor_catalog::model::stats::RelationStats::new(20000);
                s.pages = 10;
                s.tuples = 1000.0;
                s.columns = vec![pgarbor_catalog::model::stats::ColumnStats {
                    attnum: 1,
                    inherited: false,
                    null_frac: 0.0,
                    width: 4,
                    distinct: 5.0,
                    slots: Vec::new(),
                }];
                s
            })),
            0.0,
        );
        let lt_op = OpRef { op: 97, proc: 66, name: "<".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        let eq_op = OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        let c1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let c2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let v1 = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
        let rc = BoundExpr::new(
            ExprKind::RowCompare(Box::new(RowCompare {
                kind: RowCompareKind::Lt,
                left: vec![c1.clone()],
                right: vec![v1.clone()],
                ops: vec![lt_op.clone()],
                eq_ops: vec![eq_op.clone()],
            })),
            TypeId::BOOL,
        );
        let eq2 = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq_op, args: vec![c2.clone(), v1.clone()] })), TypeId::BOOL);
        let mut m = IndexMatch::whole(&idx, &[]);
        m.conds = vec![rc, eq2.clone()];
        m.columns = vec![0, 1];
        assert_eq!(boundary(&rel, &idx, &[], &m, 100.0), (1, 1.0));

        // Non-equality SAOP (`< ANY`) multiplies searches by array length but does not mark column equal.
        let arr = BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr { elements: vec![v1.clone(), v1.clone()], elem_type: oids::INT4, multidims: false })),
            TypeId::INT4_ARRAY,
        );
        let lt_any = BoundExpr::new(
            ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op: lt_op, use_or: true, left: c1, right: arr })),
            TypeId::BOOL,
        );
        m.conds = vec![lt_any, eq2];
        m.columns = vec![0, 1];
        // Since `< ANY` is not equality, col 0 is skipped using `values * sel(skipped)`:
        // without a histogram each `<` has sel 0.5, so `< ANY (2 elems)` has sel 1 - 0.5^2 = 0.75;
        // (5 * 0.75).round_ties_even() = 4.0, times 2 array elements = 8.0 (vs 2.0 if treated as `=`).
        assert_eq!(boundary(&rel, &idx, &[], &m, 100.0), (2, 8.0));
        Ok(())
    }

    #[test]
    fn cost_params_override_and_restore_all_six_gucs() {
        let base_default = crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap();
        let idx_default = crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap();
        let op_default = crate::cost::cost_node("filter", 100.0, 8, &[crate::plan::Estimate { rows: 100.0, ..Default::default() }]).unwrap();
        let f_default = fetched(500.0, 1000.0);

        {
            let _g = crate::context::install_cost_params(crate::context::CostParams {
                seq_page_cost: 3.0,
                random_page_cost: 10.0,
                effective_cache_size: 16.0,
                cpu_tuple_cost: 0.05,
                cpu_index_tuple_cost: 0.02,
                cpu_operator_cost: 0.01,
            });
            let base = crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap();
            assert!((base.total_cost - (1000.0 * 3.0 + 1000.0 * 0.05)).abs() < 1e-9);
            assert!(base.total_cost > base_default.total_cost);
            let idx = crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap();
            assert!((idx.startup_cost - 10.0).abs() < 1e-9);
            assert!((idx.total_cost - (10.0 + 10.0 * (0.02 + 0.05 + 10.0))).abs() < 1e-9);
            assert!(idx.total_cost > idx_default.total_cost);
            let flt = crate::cost::cost_node("filter", 100.0, 8, &[crate::plan::Estimate { rows: 100.0, ..Default::default() }]).unwrap();
            assert!((flt.total_cost - 1.0).abs() < 1e-9);
            assert!(flt.total_cost > op_default.total_cost);
            assert!(fetched(500.0, 1000.0) > f_default);
        }

        // Guard drop restores exact defaults.
        assert_eq!(crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap().total_cost, base_default.total_cost);
        assert_eq!(crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap().total_cost, idx_default.total_cost);
        assert_eq!(fetched(500.0, 1000.0), f_default);
    }
}
