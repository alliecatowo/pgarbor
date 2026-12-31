//! Update tracking, `DeadRows` streaming, and page placement for `heap_space`.
use std::collections::VecDeque;
use std::ops::Bound;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::physical::{chunk_tuples, max_align, stored_row, stored_values, StoredColumn};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

use super::super::{
    chunk_space, dead_key_buf, invalid_record, record_range, DeadRow, BATCH, CAPACITY,
    NEARLY_EMPTY, PREFIX,
};

/// Inline column-change mask (avoids heap allocation for tables with <= 64 columns).
#[derive(Clone, Debug)]
pub(in crate::heap_space) enum ChangedCols {
    Mask { mask: u64, len: u8 },
    Vec(Vec<bool>),
}

impl ChangedCols {
    pub(in crate::heap_space) fn of(old: &[Datum], new: &[Datum]) -> Self {
        let len = old.len().max(new.len());
        if len <= 64 {
            let mut mask = 0u64;
            for i in 0..len { if old.get(i) != new.get(i) { mask |= 1u64 << i; } }
            ChangedCols::Mask { mask, len: len as u8 }
        } else {
            ChangedCols::Vec((0..len).map(|i| old.get(i) != new.get(i)).collect())
        }
    }

    #[inline]
    pub(in crate::heap_space) fn get(&self, i: usize) -> Option<bool> {
        match *self {
            ChangedCols::Mask { mask, len } => (i < len as usize).then(|| (mask >> i) & 1 != 0),
            ChangedCols::Vec(ref v) => v.get(i).copied(),
        }
    }
}

/// True when any datum in `row` can be stored out-of-line in a TOAST table.
fn row_may_toast(row: &[Datum]) -> bool {
    row.iter().any(|d| {
        matches!(
            d,
            Datum::Text(_)
                | Datum::Bytea(_)
                | Datum::Json(_)
                | Datum::Jsonb(_)
                | Datum::Array(_)
                | Datum::Numeric(_)
                | Datum::Record(_)
                | Datum::Range(_)
                | Datum::Multirange(_)
                | Datum::TsVector(_)
                | Datum::TsQuery(_)
                | Datum::Bits(_)
                | Datum::Geo(_)
        )
    })
}

/// What an UPDATE makes of a row.
#[derive(Clone, Debug)]
pub(crate) struct Update {
    /// The indexes need an entry for the new version wherever it is.
    entry: bool,
    /// Bytes of the new version.
    size: usize,
    /// Bytes of the old version (cached to skip a second `stored_columns` allocation in `updated`).
    old_size: usize,
    /// Whether `old` contains any datum that could hold an external TOAST pointer.
    old_may_toast: bool,
    /// Which columns get another value.
    changed: ChangedCols,
}

impl Update {
    pub(crate) fn of(ex: &Executor, td: &TableDesc, old: &[Datum], new: &[Datum]) -> Result<Update> {
        // PG `HeapDetermineColumnsInfo`: a heap-only update leaves the columns of every index alone.
        let changed = ChangedCols::of(old, new);
        let entry = td
            .indexes
            .iter()
            .chain(&td.unfinished)
            .any(|i| i.method != IndexMethod::Brin && index_changed(i, &changed));
        let cols = stored_columns(td);
        let (size, _) = stored_row(&ex.cx.se.env, &cols, new)?;
        let old_may_toast = row_may_toast(old);
        let old_size = if old_may_toast {
            0
        } else {
            let (sz, _) = stored_row(&ex.cx.se.env, &cols, old)?;
            sz
        };
        Ok(Update { entry, size, old_size, old_may_toast, changed })
    }

    pub(crate) fn placement(&self) -> crate::rowstore::Placement {
        crate::rowstore::Placement { heap_only: !self.entry }
    }
}

/// The row was updated in place of `old`, whose version stays on its page.
pub(crate) fn updated(ex: &mut Executor, td: &TableDesc, rowid: u64, old: &[Datum], update: &Update) -> Result<()> {
    let key = dead_key_buf(td.oid, rowid);
    let xid = ex.txn().request_xid();
    let mut dead = match ex.txn().get(&key)? {
        Some(value) => DeadRow::decode(&value)?,
        None => DeadRow::default(),
    };
    let (size, toast_chunks) = if update.old_may_toast {
        let (size, values) = stored_values(&ex.se().env, &stored_columns(td), old)?;
        let (mut chunks, mut chunk_bytes) = (0u64, 0u64);
        let external = values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_ref().filter(|v| v.external.is_some() && update.changed.get(i) != Some(false)));
        for chunk in external.flat_map(|v| chunk_tuples(v.size)) {
            chunks = chunks.saturating_add(1);
            chunk_bytes = chunk_bytes.saturating_add(chunk_space(chunk));
        }
        (size, (chunks, chunk_bytes))
    } else {
        (update.old_size, (0, 0))
    };
    dead.prune_earlier(xid, max_align(update.size) as u64);
    let bucket = dead.bucket_mut(xid);
    bucket.versions += 1;
    bucket.bytes = bucket.bytes.saturating_add(max_align(size) as u64);
    bucket.entries += u64::from(update.entry);
    bucket.chunks = bucket.chunks.saturating_add(toast_chunks.0);
    bucket.chunk_bytes = bucket.chunk_bytes.saturating_add(toast_chunks.1);
    // The row is locked, so nobody else writes this key but a VACUUM, which must not wait for us.
    let mut stack = [0u8; 128];
    let mut heap = Vec::new();
    ex.txn().put_fresh(&key, dead.encode_with(&mut stack, &mut heap))
}

/// Whether the index uses one of these columns: as key, in INCLUDE, in an expression or its predicate.
fn index_changed(idx: &IndexDesc, changed: &ChangedCols) -> bool {
    let column = |i: i64| usize::try_from(i).ok().and_then(|i| changed.get(i)).unwrap_or(false);
    let expression = |e: &BoundExpr| e.any(&mut |e: &BoundExpr| matches!(&e.kind, ExprKind::InputRef(i) if column(i64::from(*i))));
    idx.predicate.as_ref().is_some_and(expression)
        || idx.keys.iter().chain(&idx.include).any(|k| match (&k.expr, k.column) {
            (Some(e), _) => expression(e),
            (None, Some(attnum)) => column(i64::from(attnum) - 1),
            (None, None) => false,
        })
}

pub(crate) fn stored_columns(td: &TableDesc) -> Vec<StoredColumn> {
    td.cols.iter().map(|c| StoredColumn { toast_target: td.toast_target, ..StoredColumn::from(c) }).collect()
}

// ---- reading ---------------------------------------------------------------------------------------

/// The dead rows of a table in row id order.
pub(in crate::heap_space) struct DeadRows {
    last: Vec<u8>,
    end: Bound<Vec<u8>>,
    buf: VecDeque<(u64, DeadRow)>,
    exhausted: bool,
}

impl DeadRows {
    pub(in crate::heap_space) fn new(table: Oid) -> DeadRows {
        let (start, end) = record_range(table);
        // The key of the map, which comes first, is not a row's.
        DeadRows { last: start, end, buf: VecDeque::new(), exhausted: false }
    }

    pub(in crate::heap_space) fn peek(&mut self, cx: &ExecContext) -> Result<Option<(u64, &DeadRow)>> {
        if self.buf.is_empty() && !self.exhausted {
            let batch = kv_scan_vec(&*cx.txn, Bound::Excluded(&self.last), self.end.as_ref().map(Vec::as_slice), BATCH)?;
            self.exhausted = batch.len() < BATCH;
            for (key, value) in batch {
                let rowid = key.get(PREFIX.len() + 4..).and_then(|k| <[u8; 8]>::try_from(k).ok()).ok_or_else(invalid_record)?;
                self.buf.push_back((u64::from_be_bytes(rowid), DeadRow::decode(&value)?));
                self.last = key;
            }
        }
        Ok(self.buf.front().map(|(id, row)| (*id, row)))
    }

    pub(in crate::heap_space) fn next(&mut self, cx: &ExecContext) -> Result<Option<(u64, DeadRow)>> {
        self.peek(cx)?;
        Ok(self.buf.pop_front())
    }
}

/// Assigns pages to tuples.
pub(in crate::heap_space) struct Pages {
    /// Free space an INSERT leaves on each page (`fillfactor`).
    pub(in crate::heap_space) reserve: usize,
    pub(in crate::heap_space) used: Vec<usize>,
    /// First page that may have room for a new tuple.
    pub(in crate::heap_space) cursor: usize,
}

impl Pages {
    pub(in crate::heap_space) fn page(index: usize) -> u32 {
        u32::try_from(index).unwrap_or(u32::MAX)
    }

    /// Store on `page` if it has room for it (an UPDATE may use the reserve).
    pub(in crate::heap_space) fn try_on(&mut self, page: u32, need: usize) -> bool {
        match self.used.get_mut(page as usize) {
            Some(used) if *used + need <= CAPACITY => {
                *used += need;
                true
            }
            _ => false,
        }
    }

    /// Store on the first page with room, else on a new one, which takes any tuple.
    pub(in crate::heap_space) fn insert(&mut self, need: usize) -> u32 {
        while let Some(used) = self.used.get_mut(self.cursor) {
            // PG `RelationGetBufferForTuple`: the room wanted is the tuple plus the fillfactor
            // reserve, but never less than a nearly empty page once that exceeds it.
            let wanted = if need + self.reserve > NEARLY_EMPTY { need.max(NEARLY_EMPTY) } else { need + self.reserve };
            if *used == 0 || *used + wanted <= CAPACITY {
                *used += need;
                return Pages::page(self.cursor);
            }
            self.cursor += 1;
        }
        self.used.push(need);
        Pages::page(self.used.len() - 1)
    }
}
