//! Bitmap scan nodes: `BitmapIndexScan` and `BitmapOr` produce rowid ranges (`index_method::Bitmap`),
//! `BitmapHeapScan` reads the rows.
//!
//! The ranges travel as ordinary rows `(first rowid, last rowid, recheck)`, so these nodes are
//! `RowSource`s like all others: EXPLAIN ANALYZE counts them and rescans reach them without a second
//! protocol. The conditions of an index search are evaluated once per scan start.
use std::collections::{HashMap, HashSet};

use pgarbor_types::physical::{tuple_size, HeapLayout};
use std::rc::Rc;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{BitmapHeapScan, BitmapIndexScan, IndexProbe, PlanNode, ProbeTest};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual, eval_qual};
use crate::index_method::{self, Bitmap, Search, SearchTest, Span};
use crate::node_scan::{assign_cast, lock_scan_relation, needed_mask, require_scannable};
use crate::perm;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::TableDesc;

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
}

enum Producer {
    Index { td: Rc<TableDesc>, index: usize, probes: Vec<IndexProbe> },
    Or(Vec<Box<dyn RowSource>>),
}

impl Producer {
    fn compute(&mut self, ex: &mut Executor) -> Result<Bitmap> {
        match self {
            Producer::Index { td, index, probes } => {
                let idx = &td.indexes[*index];
                let mut conds = Vec::with_capacity(probes.len());
                for p in probes.iter() {
                    let column = usize::from(p.column);
                    let ty = idx.key_cols.get(column).map(|k| k.ty).ok_or_else(|| {
                        PgError::internal(format!("index \"{}\" has no key column {column}", idx.name))
                    })?;
                    // These methods store the key itself (or its hash), so values are compared in its type.
                    let by_key = matches!(index_method::rule(idx, column)?, KeyRule::Hash | KeyRule::MinMax);
                    match search_test(ex, &p.test, by_key.then_some(ty))? {
                        Some(test) => conds.push(Search { column, test }),
                        None => return Ok(Bitmap::default()),
                    }
                }
                index_method::search(ex, idx, &conds)
            }
            Producer::Or(inputs) => {
                let mut all = Bitmap::default();
                for input in inputs {
                    let mut one = Bitmap::default();
                    while let Some(row) = input.next(ex)? {
                        one.push(row_span(&row)?);
                    }
                    all = all.union(&one);
                }
                Ok(all)
            }
        }
    }
}

/// Evaluate the value of a condition; `None` when it is NULL, which matches nothing. The elements of
/// `ANY (array)` are brought to type `key`, or stay operands of the operator when there is none.
fn search_test(ex: &mut Executor, test: &ProbeTest, key: Option<TypeId>) -> Result<Option<SearchTest>> {
    match test {
        ProbeTest::Null(is_null) => Ok(Some(SearchTest::Null(*is_null))),
        // The planner has already brought the value to a type the operator class compares.
        ProbeTest::Op { strategy, value } => {
            let v = eval(ex, value, &[])?;
            Ok((!v.is_null()).then_some(SearchTest::Op(*strategy, v)))
        }
        ProbeTest::AnyOf { strategy, values } => match eval(ex, values, &[])? {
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
                let spans = self.kind.compute(ex)?.spans().to_vec();
                self.out.insert(spans.into_iter())
            }
        };
        Ok(out.next().map(|s| span_row(&s)))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.out = None;
        if let Producer::Or(inputs) = &mut self.kind {
            for input in inputs {
                input.rescan(ex, params)?;
            }
        }
        Ok(())
    }
}

pub fn build_bitmap_index_scan(n: &BitmapIndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let td = b.table_desc(n.table.oid)?;
    let index = td.indexes.iter().position(|i| i.oid == n.index.oid).ok_or_else(|| {
        PgError::internal(format!("index \"{}\" of table \"{}\" is not maintained", n.index.name, n.table.name))
    })?;
    Ok(Box::new(BitmapSource { kind: Producer::Index { td, index, probes: n.probes.clone() }, out: None }))
}

pub fn build_bitmap_or(inputs: &[PlanNode], b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let inputs = inputs.iter().map(|i| b.child(i)).collect::<Result<Vec<_>>>()?;
    Ok(Box::new(BitmapSource { kind: Producer::Or(inputs), out: None }))
}

// ------------------------------------------------------------------------------------- heap side

struct BitmapHeapSource {
    td: Rc<TableDesc>,
    source: Box<dyn RowSource>,
    recheck: Vec<BoundExpr>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    needed: Option<Vec<bool>>,
    /// Rows of the current range.
    cursor: HeapCursor,
    /// Whether the rows of the current range need `recheck`; `None` = no current range.
    current: Option<bool>,
    locked: bool,
    done: bool,
    /// Rows the filter removed (EXPLAIN ANALYZE).
    removed: u64,
    /// Heap block accounting, kept for EXPLAIN ANALYZE only.
    blocks: Option<Blocks>,
    counter: u32,
}

/// PGArbor has no heap pages: a row's block is where PostgreSQL's heap puts it when rows are only
/// inserted (`HeapLayout`, as ANALYZE counts `relpages`).
struct Blocks {
    fillfactor: u32,
    /// Block of each rowid, computed at the first row.
    of: Option<HashMap<u64, u32>>,
    /// Blocks of the current pass.
    seen: HashSet<u32>,
    /// Blocks over all passes.
    exact: u64,
    removed_by_recheck: u64,
}

impl Blocks {
    fn visit(&mut self, ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<()> {
        if self.of.is_none() {
            let types: Vec<TypeId> = td.cols.iter().map(|c| c.ty).collect();
            let mut layout = HeapLayout::new(self.fillfactor);
            let mut cursor = HeapCursor::for_query(td.oid);
            let mut of = HashMap::new();
            let mut ticks = 0;
            while let Some((id, row)) = cursor.next(ex, td, None)? {
                ex.tick(&mut ticks)?;
                of.insert(id, layout.place(tuple_size(&ex.se().env, &types, &row)?).0);
            }
            self.of = Some(of);
        }
        if let Some(block) = self.of.as_ref().and_then(|of| of.get(&rowid)) {
            if self.seen.insert(*block) {
                self.exact += 1;
            }
        }
        Ok(())
    }
}

impl BitmapHeapSource {
    /// Next row of the bitmap that passes the recheck, or `None` at its end.
    fn next_match(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            ex.tick(&mut self.counter)?;
            let Some(recheck) = self.current else {
                let Some(row) = self.source.next(ex)? else { return Ok(None) };
                let span = row_span(&row)?;
                self.cursor.seek(span.lo, span.hi);
                self.current = Some(span.recheck);
                continue;
            };
            let Some((rowid, mut row)) = self.cursor.next(ex, &self.td, self.needed.as_deref())? else {
                self.current = None;
                continue;
            };
            if let Some(blocks) = &mut self.blocks {
                blocks.visit(ex, &self.td, rowid)?;
            }
            if self.with_rowid {
                row.push(Datum::Int8(rowid as i64));
            }
            if !recheck || passes(ex, &self.recheck, &row)? {
                return Ok(Some(row));
            }
            if let Some(blocks) = &mut self.blocks {
                blocks.removed_by_recheck += 1;
            }
        }
    }
}

fn passes(ex: &mut Executor, conds: &[BoundExpr], row: &[Datum]) -> Result<bool> {
    for c in conds {
        if !eval_qual(ex, c, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl RowSource for BitmapHeapSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        if !self.locked {
            lock_scan_relation(ex, self.td.oid, &self.td.name)?;
            self.locked = true;
        }
        while let Some(row) = self.next_match(ex)? {
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            self.removed += 1;
        }
        self.done = true;
        Ok(None)
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn bitmap_counts(&self) -> Option<(u64, u64)> {
        self.blocks.as_ref().map(|b| (b.removed_by_recheck, b.exact))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.current = None;
        self.locked = false;
        self.done = false;
        if let Some(blocks) = &mut self.blocks {
            blocks.seen.clear();
        }
        self.source.rescan(ex, params)
    }
}

pub fn build_bitmap_heap_scan(n: &BitmapHeapScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    let td = b.table_desc(n.table.oid)?;
    let source = b.child(&n.source)?;
    let blocks = b.cx.se.options.collect_stats.then(|| {
        let fillfactor = b
            .cx
            .se
            .env
            .snapshot()
            .relation(n.table.oid)
            .and_then(|r| r.options.iter().find_map(|o| o.strip_prefix("fillfactor=")?.parse().ok()))
            .unwrap_or(100);
        Blocks { fillfactor, of: None, seen: HashSet::new(), exact: 0, removed_by_recheck: 0 }
    });
    Ok(Box::new(BitmapHeapSource {
        blocks,
        source,
        recheck: n.recheck.clone(),
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        needed: needed_mask(&n.needed),
        cursor: HeapCursor::for_query(n.table.oid),
        td,
        current: None,
        locked: false,
        done: false,
        removed: 0,
        counter: 0,
    }))
}
