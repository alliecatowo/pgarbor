//! Size of a base table and selectivity of its conditions, from what ANALYZE and VACUUM recorded (PG
//! `optimizer/util/plancat.c` `estimate_rel_size`, `utils/adt/selfuncs.c`, `statistics/dependencies.c`).
//!
//! What was written since the last count ([`RowsWritten`]) makes a table grow by the pages it needs, with as many
//! rows on each page as were counted. A table nobody has counted yet has at least ten pages filled with rows of
//! its typical width. Where a column has no statistics the defaults of [`crate::cost`] hold.
use std::cmp::Ordering;

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_catalog::model::stats::{
    ColumnStats, RelationStats, index_pages, RowsWritten, KIND_CORRELATION, KIND_HISTOGRAM, KIND_MCELEM, KIND_MCV,
};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolTestKind, BoolOp, BoundExpr, ExprKind, OpExpr, ScalarArrayOp};
use pgarbor_types::context::{FuncCtx, IoConfig, TestSession};
use pgarbor_types::func;
use pgarbor_types::physical::{rows_per_page_with_fillfactor, typical_width};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::planner::CTID_ATTNUM;
use crate::scan_cost::SMALL_INDEX_PAGES;
use pgarbor_sql::predicate::strip_relabel;

mod access;
mod extended;
#[path = "relstats_sel.rs"]
mod relstats_sel;

pub use access::StatReader;
pub(crate) use relstats_sel::{clamp_rows, comparison_name, order, UNKNOWN_ARRAY_LENGTH};
use relstats_sel::{column_test, flatten, like_selectivity, regex_selectivity};

/// Pages assumed for a table without statistics.
const DEFAULT_PAGES: f64 = 10.0;
/// `DEFAULT_NUM_DISTINCT`.
const DEFAULT_DISTINCT: f64 = 200.0;
const DEFAULT_INEQ_SEL: f64 = 1.0 / 3.0;
pub(crate) const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
const DEFAULT_CONTAIN_SEL: f64 = 0.005;
const DEFAULT_EQ_SEL: f64 = 0.005;

pub(crate) struct RelEstimate<'a> {
    /// How often the scan is repeated, each time for other values of an outer row.
    pub loops: f64,
    env: &'a CatalogEnv,
    params: Option<&'a [Datum]>,
    /// The statistics are those over a whole tree of partitions.
    inherited: bool,
    table: Oid,
    pub pages: f64,
    pub tuples: f64,
    /// Share of the pages that VACUUM found to hold only visible rows (PG `allvisfrac`).
    pub visible: f64,
    /// Rows a full index has entries of, if that is known better than from its last count.
    entries: Option<f64>,
    stats: Option<&'a RelationStats>,
    extended: extended::Extended<'a>,
    /// The scans of the plan's tables, for who may see their statistics.
    readers: Vec<StatReader>,
}

/// `column OP value`, or the same condition written the other way round.
struct ColumnTest<'e> {
    /// The operator orders as the histogram of the column does.
    sorted: bool,
    attnum: i16,
    /// The function of the operator.
    proc: Oid,
    op: &'e str,
    value: &'e BoundExpr,
}

/// Pages and rows of a relation, last counted as `stats` say, now that `now` has been written, and the rows
/// its indexes have entries of if there are more. PostgreSQL takes its current number of pages and the
/// density it had when counted.
fn grown(stats: &RelationStats, now: RowsWritten, per_page: f64) -> (f64, f64, Option<f64>) {
    let (pages, tuples) = (f64::from(stats.pages.max(0)), f64::from(stats.tuples));
    let Some(then) = stats.counted_at else { return (pages, tuples, None) };
    let now_pages = match now.versions.checked_sub(then.versions) {
        Some(_) => pages + pages_of(now.versions).saturating_sub(pages_of(then.versions)) as f64,
        // The table was rewritten.
        None => pages_of(now.versions) as f64,
    };
    let inserted = now.rows.saturating_sub(then.rows);
    let entries = (inserted > 0).then(|| tuples + rows_of(inserted, per_page));
    if now_pages == pages {
        return (pages, tuples, entries);
    }
    let density = if pages > 0.0 { tuples / pages } else { per_page };
    (now_pages, (density * now_pages).round_ties_even(), entries)
}

/// Pages up to slot `slot`, which the counters of rows and versions give.
fn pages_of(slot: u64) -> u64 {
    slot.div_ceil(ROWS_PER_BLOCK)
}

/// The counters number slots, of which a page fills only the first ones.
fn rows_of(slots: u64, per_page: f64) -> f64 {
    (slots as f64 * (per_page / ROWS_PER_BLOCK as f64).min(1.0)).round_ties_even()
}

impl<'a> RelEstimate<'a> {
    /// `None` for a relation without stored rows (or, in tests, without a catalog entry).
    pub fn of(st: &PlannerState<'a>, table: Oid) -> Result<Option<RelEstimate<'a>>> {
        let env = st.ctx.env;
        if let Some(catalog) = crate::system_index::estimate(st, table) {
            return Ok(Some(catalog));
        }
        let Some(rel) = env.snapshot().relation(table).filter(|r| r.kind.has_storage()) else { return Ok(None) };
        let stats = env.snapshot().relation_stats(table).map(|s| &**s);
        let written = st.ctx.rows_written.as_ref().map_or(Ok(None), |of| of(table))?;
        let fillfactor = rel.options.iter().find_map(|o| o.strip_prefix("fillfactor=")?.parse::<u32>().ok()).unwrap_or(100);
        let per_page = f64::from(rows_per_page_with_fillfactor(
            env,
            rel.columns.iter().filter(|c| c.is_visible()).map(|c| c.type_id),
            fillfactor,
        ));
        let counted = stats.filter(|s| s.tuples >= 0.0);
        let (pages, tuples, entries) = match (counted, written) {
            (Some(s), Some(now)) => grown(s, now, per_page),
            (Some(s), None) => (f64::from(s.pages.max(0)), f64::from(s.tuples), None),
            (None, Some(now)) => {
                let pages = (pages_of(now.versions) as f64).max(DEFAULT_PAGES);
                (pages, pages * per_page, Some(rows_of(now.rows.min(now.versions), per_page)))
            }
            (None, None) => (DEFAULT_PAGES, DEFAULT_PAGES * per_page, None),
        };
        let visible = stats.map_or(0.0, |s| f64::from(s.all_visible.max(0)));
        let visible = if pages > 0.0 { (visible / pages).min(1.0) } else { 0.0 };
        let extended = extended::Extended::load(st.ctx, table, stats, false);
        Ok(Some(RelEstimate { extended, inherited: false, loops: 1.0, env, params: st.ctx.param_values.as_deref(), readers: st.stat_readers.clone(), table, pages, tuples, visible, entries, stats }))
    }

    /// A system catalog, as large as `stats` says and grown by `added` rows since.
    pub(crate) fn of_catalog(st: &PlannerState<'a>, table: Oid, stats: &'a pgarbor_catalog::model::stats::RelationStats, added: f64) -> RelEstimate<'a> {
        let env = st.ctx.env;
        let (counted_pages, counted) = (f64::from(stats.pages.max(1)), f64::from(stats.tuples.max(1.0)));
        let tuples = counted + added;
        let pages = (counted_pages * tuples / counted).ceil();
        let visible = (f64::from(stats.all_visible.max(0)) / pages).min(1.0);
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), false);
        RelEstimate { extended, inherited: false, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages, tuples, visible, entries: (added > 0.0).then_some(tuples), stats: Some(stats) }
    }

    /// A partitioned table, which has no rows of its own but `tuples` in its partitions, with the statistics taken
    /// over all of them.
    pub fn of_partitioned(st: &PlannerState<'a>, table: Oid, tuples: f64) -> Option<RelEstimate<'a>> {
        let env = st.ctx.env;
        if !env.snapshot().is_partitioned(table) {
            return None;
        }
        let stats = env.snapshot().relation_stats(table).map(|s| &**s)?;
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), true);
        Some(RelEstimate { extended, inherited: true, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages: 0.0, tuples, visible: 0.0, entries: None, stats: Some(stats) })
    }

    /// The parent of a scan of an inheritance or partition tree, with the statistics taken over the whole
    /// tree (`examine_variable` reads `stainherit` for an appendrel parent). `None` if none were collected.
    pub fn of_tree(st: &PlannerState<'a>, table: Oid) -> Result<Option<RelEstimate<'a>>> {
        let env = st.ctx.env;
        let snap = env.snapshot();
        let analyzed = |s: &&RelationStats| s.columns.iter().any(|c| c.inherited) || s.extended.iter().any(|e| e.inherited);
        let Some(stats) = snap.relation_stats(table).map(|s| &**s).filter(analyzed) else { return Ok(None) };
        let mut tuples = 0.0;
        for member in env.without_other_temp(snap.inheritance_tree(table)) {
            tuples += RelEstimate::of(st, member)?.map_or(0.0, |r| r.tuples);
        }
        let params = st.ctx.param_values.as_deref();
        let extended = extended::Extended::load(st.ctx, table, Some(stats), true);
        Ok(Some(RelEstimate { extended, inherited: true, loops: 1.0, env, params, readers: st.stat_readers.clone(), table, pages: 0.0, tuples, visible: 0.0, entries: None, stats: Some(stats) }))
    }

    /// Pages and entries of a btree index whose predicate selects the share `selected` of the rows.
    pub fn index_size(&self, idx: &Index, selected: f64) -> (f64, f64) {
        let counted = self.stats.and_then(|s| s.index(idx.oid)).filter(|s| s.tuples >= 0.0);
        let recorded = counted.map(|s| (f64::from(s.pages.max(1)), f64::from(s.tuples)));
        let live = self.entries.map(|e| e * selected);
        let needed = |entries: f64| {
            let key: usize = idx.keys.iter().map(|k| typical_width(self.env, k.type_id)).sum();
            index_pages(idx.method, entries as u64, key) as f64
        };
        let pages = match (recorded, live) {
            (Some((pages, counted)), Some(live)) if live > counted => pages.max(needed(live)),
            (Some((pages, _)), _) => pages,
            (None, Some(live)) => needed(live),
            (None, None) => SMALL_INDEX_PAGES,
        };
        // A full index has an entry for every row, a partial one as many on a page as were counted.
        let entries = match recorded.filter(|_| idx.predicate.is_some()) {
            Some((counted_pages, counted)) => (counted * pages / counted_pages).round_ties_even(),
            None => clamp_rows(self.tuples * selected),
        };
        (pages, entries)
    }

    /// Rows passing every condition, at least one.
    pub fn rows(&self, quals: &[BoundExpr]) -> f64 {
        clamp_rows(self.tuples * self.conjunction(quals))
    }

    /// Cost of evaluating `e` for a row, in operators.
    pub fn per_row(&self, e: &BoundExpr) -> f64 {
        crate::qual_order::per_row(self.env, &[], e)
    }

    /// Bytes of a row of the columns `attnums`, `None` for all of them.
    pub fn width(&self, attnums: Option<&[i16]>) -> f64 {
        let Some(rel) = self.env.snapshot().relation(self.table) else { return 0.0 };
        let read = |attnum: i16| attnums.is_none_or(|a| a.contains(&attnum) || a.contains(&0));
        let columns = rel.columns.iter().filter(|c| c.is_visible() && read(c.attnum));
        columns
            .map(|c| match self.column(c.attnum) {
                Some(s) if s.width > 0 => f64::from(s.width),
                _ => typical_width(self.env, c.type_id) as f64,
            })
            .sum()
    }

    /// Correlation of a column's order with the row order; 0 when unknown.
    pub fn correlation(&self, attnum: i16) -> f64 {
        self.column(attnum).and_then(|c| c.slot(KIND_CORRELATION)).and_then(|s| s.numbers.first()).map_or(0.0, |c| f64::from(*c))
    }

    pub(crate) fn column(&self, attnum: i16) -> Option<&'a ColumnStats> {
        match self.extended.expression_stats(attnum) {
            Some(stats) => stats,
            None => self.stats?.column(attnum, self.inherited),
        }
    }

}

#[path = "relstats_clause.rs"]
mod relstats_clause;
