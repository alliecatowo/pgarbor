//! `IndexScan` of a hash, GiST or SP-GiST index (`plan::MethodSearch`): the rows one at a time, by distance from a value
//! if the query asks for that.
//!
//! These indexes find the rows that may match (`index_method`), and the conditions are tested on each. An index-only
//! scan reads the values from the entries instead of the table. A scan by distance computes the distances of all rows
//! first, keeps them with the row ids, and fetches each row when its turn comes.
//!
//! PostgreSQL returns rows of the same distance in an order that follows from the pages of the index. That is
//! known for a GiST index of one page (`gist_order::nearest_first`). In a larger index the rows come in table order.
use std::cmp::Ordering;
use std::rc::Rc;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{PgError, Result, RowHeader, SqlState};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{IndexProbe, IndexScan, MethodSearch};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::compare::cmp_sort;
use pgarbor_types::geometry::Geo;
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual};
use crate::gist_order;
use crate::heap_space::Visibility;
use crate::index_key;
use crate::index_method::entries::HeldRows;
use crate::index_method::{self, Span};
use crate::node_bitmap::{conditions, passes, probed};
use crate::node_scan::{lock_scan_relation, needed_mask};
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::tabledesc::TableDesc;

/// Entries a page of a GiST index holds in any case, unless they are very long.
const ONE_PAGE: usize = 100;

/// Where the rows of one pass come from.
enum Rows {
    /// The ranges of a bitmap; `true` while the cursor is in one.
    Table(std::vec::IntoIter<Span>, bool),
    /// The entries of the index.
    Entries(HeldRows),
    /// Row ids by distance.
    ByDistance(std::vec::IntoIter<u64>),
    /// Iterative pgvector HNSW scan (expands batches when filtered rows fall short of LIMIT k).
    Hnsw {
        search: Box<crate::vector_index::HnswSearch>,
        batch: std::vec::IntoIter<u64>,
    },
    /// Iterative pgvector IVFFlat scan (expands probed centroid lists when filtered rows fall short of LIMIT k).
    Ivfflat {
        search: Box<crate::vector_index::IvfflatSearch>,
        batch: std::vec::IntoIter<u64>,
    },
}

struct MethodScanSource {
    /// Row id of the row returned last.
    last: Option<u64>,
    td: Rc<TableDesc>,
    /// Position in `td.indexes`.
    index: usize,
    probes: Vec<IndexProbe>,
    order_by: Vec<BoundExpr>,
    conds: Vec<BoundExpr>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    needed: Option<Vec<bool>>,
    /// The entries have everything that is read.
    only: bool,
    /// The scan of the entries reads them all, so it is not what a SERIALIZABLE transaction has read.
    reads_all_entries: bool,
    /// Counts the rows PostgreSQL would fetch from the heap (EXPLAIN ANALYZE of an index-only scan).
    visibility: Option<Visibility>,
    heap_fetches: u64,
    cursor: HeapCursor,
    /// The rows of this pass; `None` before the first.
    rows: Option<Rows>,
    locked: bool,
    done: bool,
    /// Rows the filter removed, and searches, over all passes (EXPLAIN ANALYZE).
    removed: u64,
    searches: u64,
    counter: u32,
}

/// A row, and whether its conditions are still to be tested.
type Found = (u64, Option<RowHeader>, Row, bool);

impl MethodScanSource {
    fn start(&mut self, ex: &mut Executor) -> Result<Rows> {
        self.searches += 1;
        // Fast path for pgvector HNSW / IVFFlat KNN scans.
        if !self.order_by.is_empty() {
            let td = self.td.clone();
            let idx = td.indexes.get(self.index).ok_or_else(|| PgError::internal("an index scan lost its index"))?;
            if let Some(vi) = crate::vector_index::info(ex, idx) {
                let Some(query) = crate::vector_index::eval_query_elem(ex, &self.order_by, vi.metric)? else {
                    return Ok(Rows::ByDistance(Vec::new().into_iter()));
                };
                return match vi.am {
                    pgarbor_catalog::index_am::VectorAm::Hnsw => {
                        let mut search = Box::new(crate::vector_index::HnswSearch::new_elem(ex, idx.oid, vi, query));
                        let first = search.next_batch(ex)?;
                        Ok(Rows::Hnsw { search, batch: first.into_iter() })
                    }
                    pgarbor_catalog::index_am::VectorAm::Ivfflat => {
                        let mut search = Box::new(crate::vector_index::IvfflatSearch::new_elem(ex, idx.oid, vi, query));
                        let first = search.next_batch(ex)?;
                        Ok(Rows::Ivfflat { search, batch: first.into_iter() })
                    }
                };
            }
        }
        let rows = if self.only {
            let td = self.td.clone();
            let idx = td.indexes.get(self.index).ok_or_else(|| PgError::internal("an index scan lost its index"))?;
            match conditions(ex, idx, &self.probes)? {
                None => {
                    // A condition with a NULL operand on a strict operator matches nothing.
                    self.reads_all_entries = false;
                    return Ok(Rows::ByDistance(Vec::new().into_iter()));
                }
                Some(conds) => {
                    self.reads_all_entries = index_method::note_entry_scan(ex, idx, &conds)?;
                    if !self.reads_all_entries {
                        // Selective index method (e.g. hash): probe instead of scanning all entries.
                        let found = probed(ex, &td, idx, &self.probes)?;
                        Rows::Table(found.spans().to_vec().into_iter(), false)
                    } else {
                        match key0_presence(&conds) {
                            Key0Presence::Empty => return Ok(Rows::ByDistance(Vec::new().into_iter())),
                            Key0Presence::Only(present) => Rows::Entries(HeldRows::for_presence(idx, present)?),
                            Key0Presence::Any => Rows::Entries(HeldRows::of(idx)?),
                        }
                    }
                }
            }
        } else {
            let td = self.td.clone();
            let idx = td.indexes.get(self.index).ok_or_else(|| PgError::internal("an index scan lost its index"))?;
            let found = match self.probes.as_slice() {
                [] => index_method::everything(ex, idx)?,
                probes => probed(ex, &td, idx, probes)?,
            };
            Rows::Table(found.spans().to_vec().into_iter(), false)
        };
        if self.order_by.is_empty() {
            return Ok(rows);
        }
        self.rows = Some(rows);
        let nearest = self.by_distance(ex)?;
        Ok(Rows::ByDistance(nearest.into_iter()))
    }

    fn index_desc(&self) -> Result<&crate::tabledesc::IndexDesc> {
        self.td.indexes.get(self.index).ok_or_else(|| PgError::internal("an index scan lost its index"))
    }

    /// The next row that may match.
    fn next_row(&mut self, ex: &mut Executor) -> Result<Option<Found>> {
        loop {
            ex.tick(&mut self.counter)?;
            match &mut self.rows {
                None => return Ok(None),
                Some(Rows::Table(spans, open)) => {
                    if *open {
                        if let Some((rowid, version, row)) = self.cursor.next_version(ex, &self.td, self.needed.as_deref())? {
                            return Ok(Some((rowid, Some(version), row, true)));
                        }
                        *open = false;
                    }
                    let Some(span) = spans.next() else { return Ok(None) };
                    self.cursor.seek(span.lo, span.hi);
                    *open = true;
                }
                Some(Rows::Entries(entries)) => {
                    let every = self.reads_all_entries;
                    let next = if every { ex.untracked(|ex| entries.next(ex))? } else { entries.next(ex)? };
                    let Some((rowid, value)) = next else { return Ok(None) };
                    if !every {
                        if let Some((version, row)) = self.held_row(ex, rowid, &value)?
                            && self.reached(ex, &row)?
                        {
                            return Ok(Some((rowid, version, row, true)));
                        }
                    } else if let Some((version, row)) = ex.untracked(|ex| self.held_row(ex, rowid, &value))?
                        && passes(ex, &self.conds, &row)?
                        && self.reached(ex, &row)?
                    {
                        // Only a row the search finds is read.
                        ex.cx.txn.note_read(&rowstore::row_key(self.td.oid, rowid))?;
                        return Ok(Some((rowid, version, row, false)));
                    }
                }
                Some(Rows::ByDistance(rowids)) => {
                    let Some(rowid) = rowids.next() else { return Ok(None) };
                    if let Some((version, row)) = rowstore::get_row_for_query(ex, &self.td, rowid)? {
                        return Ok(Some((rowid, Some(version), row, false)));
                    }
                }
                Some(Rows::Hnsw { search, batch }) => {
                    let rowid = match batch.next() {
                        Some(id) => id,
                        None => {
                            let next_ids = search.next_batch(ex)?;
                            if next_ids.is_empty() {
                                return Ok(None);
                            }
                            *batch = next_ids.into_iter();
                            match batch.next() {
                                Some(id) => id,
                                None => return Ok(None),
                            }
                        }
                    };
                    if let Some((version, row)) = rowstore::get_row_for_query(ex, &self.td, rowid)? {
                        return Ok(Some((rowid, Some(version), row, false)));
                    }
                }
                Some(Rows::Ivfflat { search, batch }) => {
                    let rowid = match batch.next() {
                        Some(id) => id,
                        None => {
                            let next_ids = search.next_batch(ex)?;
                            if next_ids.is_empty() {
                                return Ok(None);
                            }
                            *batch = next_ids.into_iter();
                            match batch.next() {
                                Some(id) => id,
                                None => return Ok(None),
                            }
                        }
                    };
                    if let Some((version, row)) = rowstore::get_row_for_query(ex, &self.td, rowid)? {
                        return Ok(Some((rowid, Some(version), row, false)));
                    }
                }
            }
        }
    }

    /// Whether a GiST search of PostgreSQL gets to the entry of `row` (`gist_geo`), for a scan of the entries.
    fn reached(&self, ex: &mut Executor, row: &[Datum]) -> Result<bool> {
        let idx = self.index_desc()?;
        // A condition with a NULL value finds nothing, which testing the conditions on the row does.
        let Some(conds) = conditions(ex, idx, &self.probes)? else { return Ok(true) };
        if !index_method::gist_geo::applies(idx, &conds) {
            return Ok(true);
        }
        let keys = index_key::index_values(ex, idx, row)?;
        index_method::gist_geo::reaches(idx, &conds, &keys)
    }

    /// The row an entry holds, or the one it leads to when it holds nothing. Entries come from the same snapshot as
    /// the rows, so an entry is there exactly when its row is visible.
    fn held_row(&self, ex: &mut Executor, rowid: u64, value: &[u8]) -> Result<Option<(Option<RowHeader>, Row)>> {
        if let Some(row) = index_key::method_entry_row(self.index_desc()?, value, self.td.ncols())? {
            ex.cx.txn.note_read(&rowstore::row_key(self.td.oid, rowid))?;
            return Ok(Some((None, row)));
        }
        Ok(rowstore::get_row_for_query(ex, &self.td, rowid)?.map(|(version, row)| (Some(version), row)))
    }

    /// The row ids of all matching rows, nearest first.
    fn by_distance(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        let types: Vec<TypeId> = self.order_by.iter().map(|e| e.ty).collect();
        let mut found: Vec<(u64, Vec<Datum>)> = Vec::new();
        // Points are sorted for the build of an index, by z-order and with NULL at the end.
        let mut place: Vec<(bool, u64)> = Vec::new();
        let key = self.index_desc()?.keys.first().and_then(|k| k.column).and_then(|a| usize::try_from(a - 1).ok());
        let point_key = self.index_desc()?.keys.first().is_some_and(|k| k.ty.oid == oids::POINT);
        let one_page = self.index_desc()?.method == IndexMethod::Gist;
        while let Some((rowid, _, row, _)) = self.next_row(ex)? {
            if !passes(ex, &self.conds, &row)? {
                continue;
            }
            let mut distances = Vec::with_capacity(types.len());
            for e in &self.order_by {
                distances.push(eval(ex, e, &row)?);
            }
            if one_page && found.len() < ONE_PAGE {
                place.push(match key.and_then(|slot| row.get(slot)) {
                    Some(Datum::Geo(g)) => match g.as_ref() {
                        Geo::Point(p) => (false, gist_order::z_order(p.x, p.y)),
                        _ => (false, 0),
                    },
                    Some(Datum::Null) => (point_key, 0),
                    _ => (false, 0),
                });
            }
            found.push((rowid, distances));
        }
        // PG `gist_circle_distance` and `gist_poly_distance` always set the recheck flag, so an index-only
        // scan cannot return their distances (nodeIndexonlyscan.c).
        let lossy_distance = one_page && self.index_desc()?.keys.first().is_some_and(|k| matches!(k.ty.oid, oids::CIRCLE | oids::POLYGON));
        if self.only && lossy_distance && !found.is_empty() {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "lossy distance functions are not supported in index-only scans",
            ));
        }
        let env = &ex.cx.se.env;
        let compare = |a: &[Datum], b: &[Datum]| -> Result<Ordering> {
            for ((x, y), ty) in a.iter().zip(b).zip(&types) {
                let order = cmp_sort(env, *ty, x, y, false, false)?;
                if order.is_ne() {
                    return Ok(order);
                }
            }
            Ok(Ordering::Equal)
        };
        if one_page && found.len() <= ONE_PAGE {
            let mut page: Vec<usize> = (0..found.len()).collect();
            page.sort_by_key(|&i| (place.get(i).copied().unwrap_or_default(), found.get(i).map(|f| f.0)));
            let at = |i: usize| page.get(i).and_then(|&i| found.get(i));
            let order = gist_order::nearest_first(page.len(), &mut |a, b| match (at(a), at(b)) {
                (Some(a), Some(b)) => compare(&a.1, &b.1),
                _ => Err(PgError::internal("an index page lost an entry")),
            })?;
            return Ok(order.into_iter().filter_map(|i| at(i).map(|f| f.0)).collect());
        }
        let mut failed = None;
        found.sort_by(|a, b| match compare(&a.1, &b.1) {
            Ok(order) => order.then(a.0.cmp(&b.0)),
            Err(e) => {
                failed.get_or_insert(e);
                Ordering::Equal
            }
        });
        match failed {
            Some(e) => Err(e),
            None => Ok(found.into_iter().map(|(rowid, _)| rowid).collect()),
        }
    }

    /// Count the visit to row `rowid` that an index-only scan makes in PostgreSQL.
    fn note_visit(&mut self, ex: &mut Executor, rowid: u64) -> Result<()> {
        if self.only && ex.cx.se.options.collect_stats {
            // Rows at or above visible_below are never all-visible; avoid a full table survey.
            if rowid >= Visibility::visible_below(ex, &self.td) {
                self.heap_fetches += 1;
                return Ok(());
            }
            let visibility = match self.visibility.take() {
                Some(v) => v,
                None => Visibility::of(ex, &self.td, self.td.indexes.get(self.index).map_or(0, |i| i.oid))?,
            };
            self.heap_fetches += u64::from(!visibility.covers(rowid));
            self.visibility = Some(visibility);
        }
        Ok(())
    }
}

impl RowSource for MethodScanSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        if self.rows.is_none() {
            if !self.locked {
                lock_scan_relation(ex, self.td.oid, &self.td.name)?;
                self.locked = true;
            }
            let rows = self.start(ex)?;
            self.rows = Some(rows);
        }
        while let Some((rowid, version, mut row, test)) = self.next_row(ex)? {
            if test && !passes(ex, &self.conds, &row)? {
                continue;
            }
            self.note_visit(ex, rowid)?;
            if self.with_rowid {
                row.push(pgarbor_types::tid::from_rowid(rowid)?);
            }
            if let Some(version) = &version {
                ex.push_system_columns(&mut row, self.td.oid, version, &self.system)?;
                crate::toast::add_stored_forms(ex, &mut row, &self.td, rowid, &self.system)?;
            }
            if eval_opt_qual(ex, &self.filter, &row)? {
                if let Some(Rows::Ivfflat { search, .. }) = &mut self.rows {
                    search.note_emitted(rowid);
                }
                self.last = Some(rowid);
                return Ok(Some(row));
            }
            self.removed += 1;
        }
        self.last = None;
        self.done = true;
        Ok(None)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            index_searches: Some(self.searches),
            heap_fetches: self.only.then_some(self.heap_fetches),
            ..ScanCounters::default()
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.rows = None;
        self.locked = false;
        self.done = false;
        Ok(())
    }
}

/// Whether column 0 probes of a [`KeyRule::Scan`] index restrict entries to `PRESENT`, `ABSENT`, or nothing.
enum Key0Presence {
    Any,
    Only(bool),
    Empty,
}

fn key0_presence(conds: &[index_method::Search]) -> Key0Presence {
    let mut want: Option<bool> = None;
    for c in conds {
        let next = match (c.column, &c.test) {
            (_, index_method::SearchTest::AnyOf(_, values)) if values.is_empty() => return Key0Presence::Empty,
            (0, index_method::SearchTest::Null(is_null)) => Some(!is_null),
            (0, index_method::SearchTest::Op(..) | index_method::SearchTest::AnyOf(..)) => Some(true),
            _ => None,
        };
        if let Some(p) = next {
            match want {
                None => want = Some(p),
                Some(prev) if prev != p => return Key0Presence::Empty,
                Some(_) => {}
            }
        }
    }
    want.map_or(Key0Presence::Any, Key0Presence::Only)
}

/// The scan node `n`, whose permissions are checked.
pub(crate) fn build(n: &IndexScan, search: &MethodSearch, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let td = b.table_desc(n.table.oid)?;
    if n.index_only.is_some() && (n.with_rowid || !n.system.is_empty()) {
        return Err(PgError::internal("an index-only scan has no row versions"));
    }
    let index = td.indexes.iter().position(|i| i.oid == n.index.oid);
    let index = index.ok_or_else(|| PgError::internal(format!("cache lookup failed for index {}", n.index.oid)))?;
    Ok(Box::new(MethodScanSource {
        last: None,
        index,
        probes: search.probes.clone(),
        order_by: search.order_by.clone(),
        conds: n.index_cond.clone(),
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        needed: needed_mask(&n.needed),
        only: n.index_only.is_some(),
        reads_all_entries: false,
        visibility: None,
        heap_fetches: 0,
        cursor: HeapCursor::for_query(n.table.oid),
        td,
        rows: None,
        locked: false,
        done: false,
        removed: 0,
        searches: 0,
        counter: 0,
    }))
}
