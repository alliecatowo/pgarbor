//! Bitmap scan nodes: `BitmapIndexScan`, `BitmapAnd` and `BitmapOr` produce rowid ranges (`index_method::Bitmap`),
//! `BitmapHeapScan` reads the rows.
//!
//! The ranges travel as ordinary rows `(first rowid, last rowid, recheck)`, so these nodes are
//! `RowSource`s like all others: EXPLAIN ANALYZE counts them and rescans reach them without a second
//! protocol. The conditions of an index search are evaluated once per scan start.
use std::ops::Bound;
use std::rc::Rc;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_common::{PgError, Result, RowHeader};
use pgarbor_core::overlay::ReadView;
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{BitmapHeapScan, BitmapIndexScan, IndexBounds, IndexProbe, KeyEq, NodeKind, PlanNode, ProbeTest};
use pgarbor_sql::ir::{BoundExpr, OpRef};
use pgarbor_types::{registry, Datum, TypeId};

use pgarbor_catalog::model::index::IndexMethod;
use crate::index_key;
use crate::index_method::brin;
use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual, eval_qual};
use crate::index_method::{self, Bitmap, Search, SearchTest, Span};
use crate::node_scan::{assign_cast, lock_scan_relation, needed_mask, require_scannable, RowidSource};
use crate::perm;
use crate::row_order::has_moved_rows;
use crate::rowstore::{get_row_for_query, row_key, HeapCursor, SCAN_BATCH};
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

fn span_row(s: &Span) -> Row {
    vec![Datum::Int8(s.lo as i64), Datum::Int8(s.hi as i64), Datum::Bool(s.recheck)]
}

fn row_span(row: &[Datum]) -> Result<Span> {
    match row {
        [Datum::Int8(lo), Datum::Int8(hi), Datum::Bool(recheck)] => {
            Ok(Span { lo: *lo as u64, hi: *hi as u64, recheck: *recheck })
        }
        _ => Err(PgError::internal("bitmap heap scan got a row that is not a rowid range")),
    }
}

// ------------------------------------------------------------------------------- bitmap producers

/// A bitmap that is computed on the first `next` and then handed out range by range.
struct BitmapSource {
    kind: Producer,
    out: Option<std::vec::IntoIter<Span>>,
    /// Index searches and row ids found, over all passes (EXPLAIN ANALYZE).
    searches: u64,
    /// Searches performed solely by the raw-TID inspection pass (excluded from `Index Searches`).
    extra_searches: u64,
    found: u64,
}

enum Producer {
    Range { td: Rc<TableDesc>, source: RowidSource, volatile: bool },
    Index { td: Rc<TableDesc>, index: usize, probes: Vec<IndexProbe> },
    Or(Vec<Box<dyn RowSource>>),
    And(Vec<Box<dyn RowSource>>),
}

fn bounds_volatile(bounds: &IndexBounds) -> bool {
    bounds.eq.iter().any(|eq| match eq {
        KeyEq::Value(e) | KeyEq::AnyOf(e) => pgarbor_plan::pushdown::is_volatile(e),
        KeyEq::IsNull => false,
    }) || bounds.lower.as_ref().is_some_and(|r| pgarbor_plan::pushdown::is_volatile(&r.value))
        || bounds.upper.as_ref().is_some_and(|r| pgarbor_plan::pushdown::is_volatile(&r.value))
}

/// Merge visible bitmap spans with isolated single-rowid spans for TIDs inserted after `view` opened.
/// Keeping invisible rows unmerged lets `BitmapHeapSource` count their visited heap blocks without
/// mixing them into visible spans.
fn merge_invisible_spans(visible: Vec<Span>, invisible: Vec<u64>) -> Vec<Span> {
    if invisible.is_empty() {
        return visible;
    }
    let mut out = Vec::with_capacity(visible.len() + invisible.len());
    let mut vi = visible.into_iter().peekable();
    let mut ii = invisible.into_iter().peekable();
    loop {
        match (vi.peek(), ii.peek()) {
            (Some(s), Some(&r)) if s.lo <= r => {
                if let Some(s) = vi.next() {
                    out.push(s);
                }
            }
            (Some(_), Some(_)) => {
                if let Some(r) = ii.next() {
                    out.push(Span { lo: r, hi: r, recheck: false });
                }
            }
            (Some(_), None) => {
                out.extend(vi);
                break;
            }
            (None, Some(_)) => {
                out.extend(ii.map(|r| Span { lo: r, hi: r, recheck: false }));
                break;
            }
            (None, None) => break,
        }
    }
    out
}

impl Producer {
    fn compute(&mut self, ex: &mut Executor) -> Result<Bitmap> {
        match self {
            Producer::Index { td, index, probes } => probed(ex, td, &td.indexes[*index], probes),
            Producer::Range { source, .. } => Ok(Bitmap::from_sorted(source.rowids(ex)?, false)),
            Producer::Or(inputs) => {
                let mut all = Bitmap::default();
                for input in inputs {
                    all = all.union(&bitmap_of(input, ex)?);
                }
                Ok(all)
            }
            Producer::And(inputs) => {
                let mut all: Option<Bitmap> = None;
                for input in inputs {
                    if all.as_ref().is_some_and(Bitmap::is_empty) {
                        break;
                    }
                    let one = bitmap_of(input, ex)?;
                    all = Some(all.map_or_else(|| one.clone(), |a| a.intersect(&one)));
                }
                Ok(all.unwrap_or_default())
            }
        }
    }
}

/// The rows of `idx` that pass `probes`, whose values are evaluated now.
pub(crate) fn probed(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, probes: &[IndexProbe]) -> Result<Bitmap> {
    // Planned for an index that is read whole, which only GiST and SP-GiST are.
    if probes.is_empty() {
        return index_method::everything(ex, idx);
    }
    match conditions(ex, idx, probes)? {
        Some(conds) => {
            let found = index_method::search(ex, idx, &conds)?;
            if !index_method::gist_geo::applies(idx, &conds) {
                return Ok(found);
            }
            // Only a filter: it must not count as a read of the rows the index merely proposes, which a
            // scan tells apart from those it finds (`serializable::reads_every_entry`).
            if index_method::serializable::reads_every_entry(idx) {
                return ex.untracked(|ex| reached(ex, td, idx, &conds, &found));
            }
            reached(ex, td, idx, &conds, &found)
        }
        None => Ok(Bitmap::default()),
    }
}

/// The rows of `found` a GiST search of PostgreSQL gets to (`gist_geo`).
fn reached(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, conds: &[Search], found: &Bitmap) -> Result<Bitmap> {
    let mut kept = Bitmap::default();
    let mut cursor = HeapCursor::for_query(td.oid);
    for &span in found.spans() {
        cursor.seek(span.lo, span.hi);
        while let Some((rowid, _, row)) = cursor.next_version(ex, td, None)? {
            let keys = index_key::index_values(ex, idx, &row)?;
            if index_method::gist_geo::reaches(idx, conds, &keys)? {
                kept.push(Span { lo: rowid, hi: rowid, recheck: span.recheck });
            }
        }
    }
    Ok(kept)
}

/// The conditions `probes` stand for; `None` when one of them has a NULL value and so nothing passes.
pub(crate) fn conditions(ex: &mut Executor, idx: &IndexDesc, probes: &[IndexProbe]) -> Result<Option<Vec<Search>>> {
    let mut conds = Vec::with_capacity(probes.len());
    for p in probes {
        let column = usize::from(p.column);
        let ty = idx.key_cols.get(column).map(|k| k.ty).ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has no key column {column}", idx.name))
        })?;
        // These methods store the key itself (or its hash), so values are compared in its type.
        let rule = index_method::rule(idx, column)?;
        let by_key = matches!(rule, KeyRule::Hash | KeyRule::HashBy) || rule.summarizes_values();
        match search_test(ex, &p.test, by_key.then_some(ty))? {
            Some(test) => conds.push(Search { column, test, op: operator(ex, &p.test)? }),
            None => return Ok(None),
        }
    }
    Ok(Some(conds))
}

/// Everything a bitmap producer has.
fn bitmap_of(input: &mut Box<dyn RowSource>, ex: &mut Executor) -> Result<Bitmap> {
    let mut all = Bitmap::default();
    while let Some(row) = input.next(ex)? {
        all.push(row_span(&row)?);
    }
    Ok(all)
}

/// The operator of a condition and the type of its right operand.
fn operator(ex: &Executor, test: &ProbeTest) -> Result<Option<(OpRef, TypeId)>> {
    Ok(match test {
        ProbeTest::Null(_) => None,
        ProbeTest::Op { op, value, .. } => Some((op.clone(), value.ty)),
        ProbeTest::AnyOf { op, values, .. } => {
            let env = &ex.cx.se.env;
            let elem = registry::type_info(env, registry::base_type(env, values.ty.oid))?.elem;
            Some((op.clone(), TypeId::of(elem)))
        }
    })
}

/// Evaluate the value of a condition; `None` when it is NULL, which matches nothing. The elements of
/// `ANY (array)` are brought to type `key`, or stay operands of the operator when there is none.
fn search_test(ex: &mut Executor, test: &ProbeTest, key: Option<TypeId>) -> Result<Option<SearchTest>> {
    match test {
        ProbeTest::Null(is_null) => Ok(Some(SearchTest::Null(*is_null))),
        // The planner has already brought the value to a type the operator class compares.
        ProbeTest::Op { strategy, value, .. } => {
            let v = eval(ex, value, &[])?;
            Ok((!v.is_null()).then_some(SearchTest::Op(*strategy, v)))
        }
        ProbeTest::AnyOf { strategy, values, .. } => match eval(ex, values, &[])? {
            Datum::Null => Ok(None),
            Datum::Array(a) => {
                let elem = TypeId::of(a.elem);
                let items = a.items.into_iter().filter(|v| !v.is_null()).map(|v| match key {
                    Some(key) => assign_cast(ex, v, elem, key),
                    None => Ok(v),
                });
                Ok(Some(SearchTest::AnyOf(*strategy, items.collect::<Result<_>>()?)))
            }
            _ => Err(PgError::internal("index search = ANY argument is not an array")),
        },
    }
}

impl RowSource for BitmapSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let out = match &mut self.out {
            Some(out) => out,
            None => {
                let (spans, found) = match &mut self.kind {
                    Producer::Range { td, source, volatile } => {
                        let pages = crate::stat_counts::mark_pages();
                        let visible = source.rowids(ex)?;
                        pages.count(&None, Some(&**td));
                        let vis_searches = source.searches();
                        self.searches = vis_searches.saturating_sub(self.extra_searches);
                        if !*volatile && let Some(view) = ex.cx.stmt.view.clone() {
                            // PG `MultiExecBitmapIndexScan` (`nodeBitmapIndexscan.c:104`) counts
                            // every TID returned by `index_getbitmap()`, including rows inserted by
                            // the current command that `BitmapHeapScan` subsequently skips via its
                            // snapshot.
                            let saved = ex.cx.stmt.view.take();
                            let raw_res = source.rowids(ex);
                            ex.cx.stmt.view = saved;
                            let raw = raw_res?;
                            self.extra_searches = self
                                .extra_searches
                                .saturating_add(source.searches().saturating_sub(vis_searches));
                            let mut invisible = Vec::new();
                            for &rowid in &raw {
                                if visible.binary_search(&rowid).is_err()
                                    && ex.cx.txn.view_get(&view, &row_key(td.oid, rowid))?.is_none()
                                {
                                    invisible.push(rowid);
                                }
                            }
                            let found = raw.len().max(visible.len()) as u64;
                            let vis_spans = Bitmap::from_sorted(visible, false).spans().to_vec();
                            (merge_invisible_spans(vis_spans, invisible), found)
                        } else {
                            let found = visible.len() as u64;
                            (Bitmap::from_sorted(visible, false).spans().to_vec(), found)
                        }
                    }
                    _ => {
                        let index = match &self.kind {
                            Producer::Index { td, index, .. } => crate::stat_counts::reads(ex, td.indexes[*index].oid),
                            _ => None,
                        };
                        let pages = crate::stat_counts::mark_pages();
                        let spans = self.kind.compute(ex)?.spans().to_vec();
                        let td = match &self.kind {
                            Producer::Index { td, .. } => Some(&**td),
                            _ => None,
                        };
                        pages.count(&index, td);
                        if matches!(self.kind, Producer::Index { .. }) {
                            self.searches += 1;
                        }
                        // A span of a lossy index can be open-ended, so the count stops at the largest number.
                        let found = match &self.kind {
                            Producer::Index { td, index, .. } if td.indexes[*index].method == IndexMethod::Brin => {
                                brin::found_rows(ex, td, &td.indexes[*index], &spans)?
                            }
                            _ => spans.iter().fold(0u64, |n, s| n.saturating_add((s.hi - s.lo).saturating_add(1))),
                        };
                        (spans, found)
                    }
                };
                self.found = self.found.saturating_add(found);
                self.out.insert(spans.into_iter())
            }
        };
        Ok(out.next().map(|s| span_row(&s)))
    }

    fn scan_counters(&self) -> ScanCounters {
        let is_index = !matches!(self.kind, Producer::And(_) | Producer::Or(_));
        ScanCounters {
            index_searches: is_index.then_some(self.searches),
            // PostgreSQL does not count the rows of a BitmapAnd or BitmapOr.
            bitmap_rows: Some(if is_index { self.found } else { 0 }),
            ..ScanCounters::default()
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.out = None;
        if let Producer::And(inputs) | Producer::Or(inputs) = &mut self.kind {
            for input in inputs {
                input.rescan(ex, params)?;
            }
        }
        Ok(())
    }
}

pub fn build_bitmap_index_scan(n: &BitmapIndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    if let Some(bounds) = &n.bounds {
        let td = b.table_desc(n.table.oid)?;
        let source = RowidSource::new(n, bounds, b)?;
        let volatile = bounds_volatile(bounds);
        return Ok(Box::new(BitmapSource {
            kind: Producer::Range { td, source, volatile },
            out: None,
            searches: 0,
            extra_searches: 0,
            found: 0,
        }));
    }
    let td = b.table_desc(n.table.oid)?;
    let index = td.indexes.iter().position(|i| i.oid == n.index.oid).ok_or_else(|| {
        PgError::internal(format!("index \"{}\" of table \"{}\" is not maintained", n.index.name, n.table.name))
    })?;
    Ok(Box::new(BitmapSource { kind: Producer::Index { td, index, probes: n.probes.clone() }, out: None, searches: 0, extra_searches: 0, found: 0 }))
}

pub fn build_bitmap_and(inputs: &[PlanNode], b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let inputs = inputs.iter().map(|i| b.child(i)).collect::<Result<Vec<_>>>()?;
    Ok(Box::new(BitmapSource { kind: Producer::And(inputs), out: None, searches: 0, extra_searches: 0, found: 0 }))
}

pub fn build_bitmap_or(inputs: &[PlanNode], b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let inputs = inputs.iter().map(|i| b.child(i)).collect::<Result<Vec<_>>>()?;
    Ok(Box::new(BitmapSource { kind: Producer::Or(inputs), out: None, searches: 0, extra_searches: 0, found: 0 }))
}

// ------------------------------------------------------------------------------------- heap side

struct BitmapHeapSource {
    /// Where the rows fetched are counted.
    reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Row id of the row fetched last.
    last: Option<u64>,
    /// The search gives rows PostgreSQL's would not: a SERIALIZABLE transaction has read only those that pass
    /// the recheck.
    finds_extra: bool,
    td: Rc<TableDesc>,
    source: Box<dyn RowSource>,
    recheck: Vec<BoundExpr>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    needed: Option<Vec<bool>>,
    /// Rows of the current range.
    cursor: HeapCursor,
    /// Whether the rows of the current range need `recheck`; `None` = no current range.
    current: Option<bool>,
    /// Current span being scanned, and whether `cursor.next_version` yielded a visible row in it.
    cur_span: Option<Span>,
    span_visited: bool,
    /// Whether this pass has looked for rows that are not where their row id is.
    started: bool,
    /// With such rows: every row of the bitmap by the position its index entries have (PG `ctid` order),
    /// and whether it needs `recheck`.
    placed: Option<std::vec::IntoIter<(u64, bool)>>,
    locked: bool,
    done: bool,
    /// Rows the filter removed (EXPLAIN ANALYZE).
    removed: u64,
    /// Rows the recheck removed, and heap pages visited, over all passes (EXPLAIN ANALYZE).
    rechecked: u64,
    blocks: u64,
    /// The last page counted in `blocks`.
    block: Option<u64>,
    /// Rows a page of the table holds in PostgreSQL's layout, by the typical width of its columns.
    counter: u32,
    /// In a participant of a parallel plan: which bitmap rows are its own.
    claim: Option<crate::node_gather::Claim>,
}

impl BitmapHeapSource {
    /// Move to the next range of the bitmap; `None` at its end.
    fn next_range(&mut self, ex: &mut Executor) -> Result<Option<bool>> {
        let Some(row) = ex.tracked(|ex| self.source.next(ex))? else { return Ok(None) };
        let span = row_span(&row)?;
        self.cursor.seek(span.lo, span.hi);
        self.cur_span = Some(span);
        self.span_visited = false;
        Ok(Some(span.recheck))
    }

    /// The rows of the whole bitmap in the order of a PostgreSQL bitmap, which holds the `ctid` of index
    /// entries: a chain of heap-only updates stays where its first version was.
    fn place_rows(&mut self, ex: &mut Executor) -> Result<Vec<(u64, bool)>> {
        let mut rows = Vec::new();
        while let Some(recheck) = self.next_range(ex)? {
            while let Some((rowid, version)) = self.cursor.next_place(ex)? {
                ex.tick(&mut self.counter)?;
                rows.push((version.root, rowid, recheck));
            }
        }
        rows.sort_unstable();
        Ok(rows.into_iter().map(|(_, rowid, recheck)| (rowid, recheck)).collect())
    }

    /// The next row of the bitmap, and whether it needs `recheck`.
    fn next_row(&mut self, ex: &mut Executor) -> Result<Option<(u64, RowHeader, Row, bool)>> {
        if !std::mem::replace(&mut self.started, true) && has_moved_rows(ex, self.td.oid)? {
            self.placed = Some(self.place_rows(ex)?.into_iter());
        }
        loop {
            ex.tick(&mut self.counter)?;
            if let Some(placed) = &mut self.placed {
                let Some((rowid, recheck)) = placed.next() else { return Ok(None) };
                let pages = crate::stat_counts::mark_pages();
                let found = get_row_for_query(ex, &self.td, rowid)?;
                pages.count(&self.reads, Some(&self.td));
                let Some((version, row)) = found else { continue };
                crate::stat_counts::add(&self.reads, |c| &c.fetched);
                return Ok(Some((rowid, version, row, recheck)));
            }
            let recheck = match self.current {
                Some(recheck) => recheck,
                None => {
                    let Some(recheck) = self.next_range(ex)? else { return Ok(None) };
                    *self.current.insert(recheck)
                }
            };
            let pages = crate::stat_counts::mark_pages();
            let next = self.cursor.next_version(ex, &self.td, self.needed.as_deref())?;
            pages.count(&self.reads, Some(&self.td));
            match next {
                Some((rowid, version, row)) => {
                    self.span_visited = true;
                    crate::stat_counts::add(&self.reads, |c| &c.fetched);
                    return Ok(Some((rowid, version, row, recheck)));
                }
                None => {
                    if !self.span_visited
                        && let (Some(span), Some(view)) = (self.cur_span.take(), ex.cx.stmt.view.clone())
                    {
                        count_invisible_blocks(ex, &self.td, &view, span, &mut self.block, &mut self.blocks)?;
                    }
                    self.cur_span = None;
                    self.current = None;
                }
            }
        }
    }

    /// Next row of the bitmap that passes the recheck, or `None` at its end.
    fn next_match(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            let next = if self.finds_extra { ex.untracked(|ex| self.next_row(ex))? } else { self.next_row(ex)? };
            let Some((rowid, version, mut row, recheck)) = next else { return Ok(None) };
            if self.claim.as_mut().is_some_and(|c| !c.mine()) {
                continue;
            }
            self.last = Some(rowid);
            let block = Some(version.slot.saturating_sub(1) / pgarbor_common::page::ROWS_PER_BLOCK);
            if block != self.block {
                self.block = block;
                self.blocks += 1;
            }
            if self.with_rowid {
                row.push(pgarbor_types::tid::from_rowid(rowid)?);
            }
            ex.push_system_columns(&mut row, self.td.oid, &version, &self.system)?;
            crate::toast::add_stored_forms(ex, &mut row, &self.td, rowid, &self.system)?;
            if !recheck || passes(ex, &self.recheck, &row)? {
                if self.finds_extra {
                    ex.txn().note_read(&row_key(self.td.oid, rowid))?;
                }
                return Ok(Some(row));
            }
            self.rechecked += 1;
        }
    }
}

/// Count heap blocks visited for rows in `span` that were written after `view` opened and thus
/// skipped as invisible by `BitmapHeapScan`.
fn count_invisible_blocks(
    ex: &mut Executor,
    td: &TableDesc,
    view: &ReadView,
    span: Span,
    last_block: &mut Option<u64>,
    blocks: &mut u64,
) -> Result<()> {
    let end = row_key(td.oid, span.hi);
    let mut lower = Bound::Included(row_key(td.oid, span.lo).to_vec());
    loop {
        let batch = kv_scan_vec(&*ex.cx.txn, lower.as_ref().map(Vec::as_slice), Bound::Included(&end), SCAN_BATCH)?;
        let short = batch.len() < SCAN_BATCH;
        let last_key = batch.last().map(|(k, _)| k.clone());
        for (k, v) in batch {
            if !view.written(&k) || k.len() < 12 {
                continue;
            }
            let rowid_bytes: [u8; 8] = k[4..12].try_into().map_err(|_| PgError::internal("short row key"))?;
            let rowid = u64::from_be_bytes(rowid_bytes);
            let (header, _) = RowHeader::split(rowid, &v)?;
            let block = Some(header.slot.saturating_sub(1) / pgarbor_common::page::ROWS_PER_BLOCK);
            if block != *last_block {
                *last_block = block;
                *blocks += 1;
            }
        }
        if short {
            break;
        }
        match last_key {
            Some(k) => lower = Bound::Excluded(k),
            None => break,
        }
    }
    Ok(())
}

pub(crate) fn passes(ex: &mut Executor, conds: &[BoundExpr], row: &[Datum]) -> Result<bool> {
    for c in conds {
        if !eval_qual(ex, c, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl RowSource for BitmapHeapSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        if !self.locked {
            lock_scan_relation(ex, self.td.oid, &self.td.name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
        }
        while let Some(row) = self.next_match(ex)? {
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            self.removed += 1;
        }
        self.done = true;
        self.last = None;
        Ok(None)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            removed_by_recheck: Some(self.rechecked),
            heap_blocks: Some(self.blocks),
            ..ScanCounters::default()
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.current = None;
        self.cur_span = None;
        self.span_visited = false;
        self.started = false;
        self.placed = None;
        self.block = None;
        self.locked = false;
        self.done = false;
        self.source.rescan(ex, params)
    }
}

/// Whether an index search below `source` gives rows PostgreSQL's would not.
fn finds_extra(td: &TableDesc, source: &PlanNode) -> bool {
    match &source.kind {
        NodeKind::BitmapIndexScan(n) => {
            td.indexes.iter().any(|i| i.oid == n.index.oid && index_method::serializable::reads_every_entry(i))
        }
        _ => source.children().into_iter().any(|c| finds_extra(td, c)),
    }
}

pub fn build_bitmap_heap_scan(node: &PlanNode, n: &BitmapHeapScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    let td = b.table_desc(n.table.oid)?;
    let source = b.child(&n.source)?;
    let claim = b.participant.as_ref().and_then(|p| p.share(node)).map(crate::node_gather::Claim::new);
    Ok(Box::new(BitmapHeapSource {
        last: None,
        source,
        recheck: n.recheck.clone(),
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        needed: needed_mask(&n.needed),
        cursor: HeapCursor::for_query(n.table.oid),
        finds_extra: finds_extra(&td, &n.source),
        td,
        current: None,
        cur_span: None,
        span_visited: false,
        started: false,
        placed: None,
        locked: false,
        done: false,
        removed: 0,
        rechecked: 0,
        reads: None,
        blocks: 0,
        block: None,
        counter: 0,
        claim,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_invisible_spans_keeps_invisible_rows_unmerged_and_sorted() {
        let vis = vec![Span { lo: 1, hi: 2, recheck: false }, Span { lo: 5, hi: 6, recheck: true }];
        let inv = vec![3, 4, 7];
        assert_eq!(
            merge_invisible_spans(vis, inv),
            vec![
                Span { lo: 1, hi: 2, recheck: false },
                Span { lo: 3, hi: 3, recheck: false },
                Span { lo: 4, hi: 4, recheck: false },
                Span { lo: 5, hi: 6, recheck: true },
                Span { lo: 7, hi: 7, recheck: false },
            ]
        );
    }

    #[test]
    fn merge_invisible_spans_handles_empty_sides() {
        let vis = vec![Span { lo: 2, hi: 3, recheck: false }];
        assert_eq!(merge_invisible_spans(vis.clone(), vec![]), vis);
        assert_eq!(merge_invisible_spans(vec![], vec![1]), vec![Span { lo: 1, hi: 1, recheck: false }]);
    }
}
