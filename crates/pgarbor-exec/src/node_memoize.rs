//! `Memoize`: the rows the inner side of a nested loop returned for the last values of its parameters (PG
//! `nodeMemoize.c`). Layout: plan.rs `MemoizeNode`.
//!
//! The nested loop restarts this node for each outer row. The keys are evaluated in the frame of its parameters. When the
//! cache has all rows for them, the input is not touched; otherwise it is restarted, and its rows are kept as they are
//! read. A cache that needs more than `work_mem * hash_mem_multiplier` gives up the entries not used for the longest time.
//! An entry that does not fit by itself is given up too, and its rows are passed on from the input.
//!
//! An entry is of use only while every other parameter the input reads stays the same: those of the frames further out. A
//! new epoch of the enclosing frame therefore empties the cache.
//!
//! Sizes are those PostgreSQL's structures take, which EXPLAIN ANALYZE shows and by which the cache is limited.
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_plan::explain_fmt::{CacheReport, ScanCounters};
use pgarbor_plan::plan::{MemoizeNode, PlanNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
use pgarbor_types::{tuple, Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::eval_exprs;
use crate::memory_model::{hash_mem, minimal_tuple};
use crate::runtime::{Executor, Row, RowSource};

/// `sizeof(MemoizeEntry) + sizeof(MemoizeKey)`.
const ENTRY_BYTES: usize = 24 + 24;
/// `sizeof(MemoizeTuple)`.
const TUPLE_BYTES: usize = 16;

enum EntryRows {
    Filling(Vec<Row>),
    Ready(Rc<[Row]>),
}

impl Default for EntryRows {
    fn default() -> Self {
        Self::Filling(Vec::new())
    }
}

#[derive(Default)]
struct Entry {
    rows: EntryRows,
    /// The input had no more rows for the key.
    complete: bool,
    bytes: usize,
    /// When it was used last.
    used: u64,
}

/// What the rows of the current pass come from.
enum Pass {
    /// Nothing was asked for yet.
    New,
    Cached { rows: Rc<[Row]>, next: usize },
    /// From the input, and into the entry of this key.
    Filling(Vec<u8>),
    /// From the input alone.
    Bypass,
    Done,
}

struct MemoizeOp {
    input: Box<dyn RowSource>,
    keys: Vec<BoundExpr>,
    key_columns: Vec<KeyColumn>,
    key_types: Vec<TypeId>,
    row_types: Vec<TypeId>,
    /// Keys are the same only if their bytes are.
    binary: bool,
    entries: HashMap<Vec<u8>, Entry>,
    /// Keys of the entries by their last use.
    by_use: BTreeMap<u64, Vec<u8>>,
    uses: u64,
    params: Vec<Datum>,
    pass: Pass,
    /// Epoch of the enclosing frame the entries belong to.
    outside: Option<u64>,
    bytes: usize,
    limit: usize,
    peak: usize,
    report: CacheReport,
}

impl MemoizeOp {
    fn key(&self, ex: &mut Executor) -> Result<(Vec<u8>, usize)> {
        let values = eval_exprs(ex, &self.keys, &[])?;
        let size = ENTRY_BYTES + minimal_tuple(ex.cx, &self.key_types, &values).unwrap_or_default();
        let key = if self.binary { tuple::encode_row(&values)? } else { encode_key_vec(&ex.se().env, &self.key_columns, &values)? };
        Ok((key, size))
    }

    fn drop_entry(&mut self, key: &[u8]) {
        if let Some(entry) = self.entries.remove(key) {
            self.by_use.remove(&entry.used);
            self.bytes = self.bytes.saturating_sub(entry.bytes);
        }
    }

    /// Give up entries until the rest fits. `false` if the one of `key` went, too.
    fn make_room(&mut self, key: &[u8]) -> bool {
        if self.bytes <= self.limit {
            return true;
        }
        self.peak = self.peak.max(self.bytes);
        let mut kept = true;
        while self.bytes > self.limit {
            let Some((_, oldest)) = self.by_use.pop_first() else { break };
            kept &= oldest != key;
            self.drop_entry(&oldest);
            self.report.evictions += 1;
        }
        kept
    }

    /// Look the parameters up, and restart the input if they are new.
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let (key, size) = self.key(ex)?;
        self.uses += 1;
        let now = self.uses;
        if let Some(entry) = self.entries.get_mut(&key) {
            self.by_use.remove(&entry.used);
            entry.used = now;
            self.by_use.insert(now, key.clone());
            if entry.complete
                && let EntryRows::Ready(rows) = &entry.rows
            {
                self.report.hits += 1;
                self.pass = Pass::Cached { rows: Rc::clone(rows), next: 0 };
                return Ok(());
            }
            // The last pass did not read all its rows.
            self.bytes = self.bytes.saturating_sub(entry.bytes.saturating_sub(size));
            entry.bytes = size;
            entry.rows = EntryRows::default();
            entry.complete = false;
        } else {
            self.entries.insert(key.clone(), Entry { bytes: size, used: now, ..Entry::default() });
            self.by_use.insert(now, key.clone());
            self.bytes += size;
        }
        self.report.misses += 1;
        self.pass = if self.make_room(&key) {
            Pass::Filling(key)
        } else {
            self.report.overflows += 1;
            Pass::Bypass
        };
        let params = std::mem::take(&mut self.params);
        let started = self.input.rescan(ex, &params);
        self.params = params;
        started
    }

    fn keep(&mut self, ex: &Executor, key: &[u8], row: &Row) -> bool {
        let size = TUPLE_BYTES + minimal_tuple(ex.cx, &self.row_types, row).unwrap_or_default();
        if let Some(entry) = self.entries.get_mut(key) {
            if let EntryRows::Filling(rows) = &mut entry.rows {
                rows.push(row.clone());
            }
            entry.bytes += size;
            self.bytes += size;
        }
        self.make_room(key)
    }
}

impl RowSource for MemoizeOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if matches!(self.pass, Pass::New) {
            self.start(ex)?;
        }
        match std::mem::replace(&mut self.pass, Pass::Done) {
            Pass::Cached { rows, next } => {
                let row = rows.get(next).cloned();
                if row.is_some() {
                    self.pass = Pass::Cached { rows, next: next + 1 };
                }
                Ok(row)
            }
            Pass::Filling(key) => match self.input.next(ex)? {
                Some(row) => {
                    self.pass = if self.keep(ex, &key, &row) {
                        Pass::Filling(key)
                    } else {
                        self.report.overflows += 1;
                        Pass::Bypass
                    };
                    Ok(Some(row))
                }
                None => {
                    if let Some(entry) = self.entries.get_mut(&key) {
                        if let EntryRows::Filling(rows) = std::mem::take(&mut entry.rows) {
                            entry.rows = EntryRows::Ready(Rc::from(rows));
                        }
                        entry.complete = true;
                    }
                    Ok(None)
                }
            },
            Pass::Bypass => {
                let row = self.input.next(ex)?;
                if row.is_some() {
                    self.pass = Pass::Bypass;
                }
                Ok(row)
            }
            Pass::New | Pass::Done => Ok(None),
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        let outside = ex.outside_epoch();
        if self.outside.replace(outside).is_some_and(|before| before != outside) {
            self.entries.clear();
            self.by_use.clear();
            self.peak = self.peak.max(self.bytes);
            self.bytes = 0;
        }
        self.params = params.to_vec();
        self.pass = Pass::New;
        Ok(())
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.input.removed_by_filter()
    }

    fn scan_counters(&self) -> ScanCounters {
        let bytes = if self.peak > 0 { self.peak } else { self.bytes };
        let cache = CacheReport { kilobytes: bytes.div_ceil(1024) as u64, ..self.report };
        ScanCounters { cache: (cache.misses > 0).then_some(cache), ..ScanCounters::default() }
    }
}

/// Builds a Memoize operator (module docs).
pub fn build_memoize(_node: &PlanNode, n: &MemoizeNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let input = b.child(&n.input)?;
    let key_types: Vec<TypeId> = n.keys.iter().map(|k| k.ty).collect();
    Ok(Box::new(MemoizeOp {
        input,
        key_columns: n.keys.iter().map(|k| KeyColumn { collation: k.collation, ..KeyColumn::asc(k.ty) }).collect(),
        keys: n.keys.clone(),
        key_types,
        row_types: n.input.out_types(),
        binary: n.binary,
        entries: HashMap::new(),
        by_use: BTreeMap::new(),
        uses: 0,
        params: Vec::new(),
        pass: Pass::New,
        outside: None,
        bytes: 0,
        limit: hash_mem(b.cx),
        peak: 0,
        report: CacheReport::default(),
    }))
}
