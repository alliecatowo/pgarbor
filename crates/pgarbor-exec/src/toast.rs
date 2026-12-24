//! Values PostgreSQL stores outside their row, in the TOAST table (amendment `exec-toast-values`).
//!
//! PGArbor keeps every value with its row. What PostgreSQL would have done with it follows from the row,
//! from the settings of the columns when it was written, and from the identity the value got then
//! ([`LongValue`], in the row's header). From these come the rows of the TOAST table ([`ToastScan`])
//! and what `pg_column_size`, `pg_column_compression` and `pg_column_toast_chunk_id` tell of a column.
use std::collections::VecDeque;

use pgarbor_catalog::model::Persistence;
use pgarbor_common::{LongValue, Oid, PgError, Result, RowHeader, SqlState, FIRST_NORMAL_OID};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::VirtualScan;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::physical::{chunk_tuples, movable_columns, stored_values, FreeSpaceLayout, StoredColumn, StoredValue, TOAST_CHUNK};
use pgarbor_types::varlena::{self, Compression};
use pgarbor_types::{Datum, TypeEnv};

use crate::build::BuildCtx;
use crate::eval::eval_opt_qual;
use crate::heap_space::stored_columns;
use crate::rowstore::{self, HeapCursor};
use crate::rowver::{CTID, XMAX};
use crate::runtime::{Executor, Row, RowSource};
use crate::tabledesc::{build_table_desc, TableDesc};

/// A row of this many encoded bytes may be too long for PostgreSQL to store it as it is: the encoding
/// needs at least an eighth of the bytes.
pub(crate) const MAYBE_LONG: usize = 2032 / 8;

/// What to remember of the long values of a row about to be written, whose encoding has `encoded` bytes.
/// `replaces`: the key of the version it replaces, whose unchanged values keep their identity, except in
/// the columns `computed`: what a function or operator returns is a new value, whatever its bytes.
pub(crate) fn long_values(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    encoded: usize,
    replaces: Option<&[u8]>,
    computed: &[i16],
) -> Result<Vec<LongValue>> {
    if encoded < MAYBE_LONG {
        if let Some(key) = replaces {
            lock_for_dropped(ex, td.oid, key, 0)?;
        }
        return Ok(Vec::new());
    }
    let mut kept: Vec<LongValue> = Vec::new();
    let mut outside: Vec<u16> = Vec::new();
    if let Some(old) = replaces.map(|key| ex.txn().get(key)).transpose()?.flatten() {
        let values = RowHeader::long_values(&old)?;
        if !values.is_empty() {
            let before = rowstore::decode_row(td, &old, None)?;
            let same = |v: &LongValue| {
                !computed.iter().any(|a| u16::try_from(*a) == Ok(v.attnum))
                    && (v.attnum as usize).checked_sub(1).is_some_and(|i| before.get(i) == row.get(i))
            };
            let stays = compressed_attnums(ex, td, &before, &values)?;
            outside = external_attnums(ex, td, &before, &values)?;
            kept = values.into_iter().filter(same).map(|v| LongValue { compressed: stays.contains(&v.attnum), ..v }).collect();
        }
    }
    let stay = kept.len();
    let mut values = with_kept_values(ex, td, row, kept, &outside)?;
    crate::carried::apply(&ex.rt.carried, td, row, &mut values);
    if let Some(key) = replaces {
        lock_for_dropped(ex, td.oid, key, stay)?;
    }
    Ok(values)
}

/// PG opens the TOAST table of `relid` with ROW EXCLUSIVE to write or delete a value of it.
fn lock_toast(ex: &mut Executor, relid: Oid) -> Result<()> {
    let toast = ex.se().env.snapshot().relation(relid).and_then(|r| r.toast.as_ref().map(|t| t.table));
    let Some(toast) = toast else { return Ok(()) };
    if !ex.txn().lock_relation(toast, LockMode::RowExclusive, WaitPolicy::Block)? {
        return Err(crate::error::relation_lock_not_available(&format!("pg_toast_{relid}")));
    }
    Ok(())
}

/// Lock the TOAST table when the version of a row at `key` has more long values than the `stay` that are
/// kept: the others are deleted from it.
pub(crate) fn lock_for_dropped(ex: &mut Executor, relid: Oid, key: &[u8], stay: usize) -> Result<()> {
    if ex.se().env.snapshot().relation(relid).is_none_or(|r| r.toast.is_none()) {
        return Ok(());
    }
    let old = ex.txn().get(key)?;
    let had = old.map(|old| RowHeader::long_values(&old)).transpose()?.map_or(0, |values| values.len());
    if had > stay {
        lock_toast(ex, relid)?;
    }
    Ok(())
}

/// [`long_values`] of a row that moves to a new storage as it is (CLUSTER, VACUUM FULL), where its values
/// are stored by the present settings. They keep their identities, and a value that may be compressed
/// already stays so.
pub(crate) fn moved_values(
    ex: &mut Executor,
    td: &TableDesc,
    row: &[Datum],
    encoded: usize,
    mut old: Vec<LongValue>,
) -> Result<Vec<LongValue>> {
    if encoded < MAYBE_LONG {
        return Ok(Vec::new());
    }
    let columns = stored_columns(td);
    let stays = compressed_attnums(ex, td, row, &old)?;
    for v in &mut old {
        v.compressed = stays.contains(&v.attnum);
        let Some(i) = (v.attnum as usize).checked_sub(1).filter(|i| *i < columns.len()) else { continue };
        if v.storage == b'e' {
            v.lz4 = method_of(ex, td, i) == Compression::Lz4;
        }
        v.storage = storage_of(ex, &columns[i]);
    }
    with_kept_values(ex, td, row, old, &[])
}

/// The columns whose values a stored row holds compressed.
fn compressed_attnums(ex: &Executor, td: &TableDesc, row: &[Datum], values: &[LongValue]) -> Result<Vec<u16>> {
    let (_, forms) = stored_values(&ex.se().env, &columns_as_written(&stored_columns(td), values), row)?;
    let compressed = |v: &&LongValue| {
        let form = (v.attnum as usize).checked_sub(1).and_then(|i| forms.get(i));
        form.and_then(Option::as_ref).is_some_and(|f| f.compressed.is_some())
    };
    Ok(values.iter().filter(compressed).map(|v| v.attnum).collect())
}

/// The values of the columns of a stored row that are out of line: `values` is its list of long values.
fn external_attnums(ex: &Executor, td: &TableDesc, row: &[Datum], values: &[LongValue]) -> Result<Vec<u16>> {
    let (_, forms) = stored_values(&ex.se().env, &columns_as_written(&stored_columns(td), values), row)?;
    let external = |v: &&LongValue| {
        let form = (v.attnum as usize).checked_sub(1).and_then(|i| forms.get(i));
        form.and_then(Option::as_ref).is_some_and(|f| f.external.is_some())
    };
    Ok(values.iter().filter(external).map(|v| v.attnum).collect())
}

/// The long values of `row`, where `kept` are the values of its old version. A kept value whose attnum is in
/// `outside` was out of line in the old version: it stays so, even when the row now fits, as PostgreSQL keeps
/// the pointer of an unchanged value on UPDATE. Its storage is then recorded as [`PINNED`].
fn with_kept_values(ex: &mut Executor, td: &TableDesc, row: &[Datum], kept: Vec<LongValue>, outside: &[u16]) -> Result<Vec<LongValue>> {
    let Some(relation) = ex.se().env.snapshot().relation(td.oid) else { return Ok(Vec::new()) };
    let toast = relation.toast.as_ref().map(|t| t.table);
    // A temporary table has no TOAST relation here, but its values keep the method they were written with.
    // Their number is 0: nothing but their place tells them apart.
    if toast.is_none() && relation.persistence != Persistence::Temp {
        return Ok(Vec::new());
    }
    let columns = stored_columns(td);
    let movable = movable_columns(&ex.se().env, &columns, row)?;
    let pinned = |v: &LongValue| outside.contains(&v.attnum);
    let mut wanted: Vec<usize> = movable.clone();
    for v in kept.iter().filter(|v| pinned(v)) {
        if let Some(i) = (v.attnum as usize).checked_sub(1).filter(|i| *i < columns.len()) {
            if !wanted.contains(&i) {
                wanted.push(i);
            }
        }
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let new = wanted.iter().filter(|i| !kept.iter().any(|v| v.attnum as usize == **i + 1)).count() as u64;
    // The numbers of the TOAST table's own rows serve as identities of its values.
    let mut ids = match toast {
        Some(toast) if new > 0 => ex.txn().alloc_slots(toast, new)?,
        _ => 0..0,
    };
    let mut values = Vec::with_capacity(wanted.len());
    for i in wanted {
        if let Some(v) = kept.iter().find(|v| v.attnum as usize == i + 1) {
            values.push(if pinned(v) { LongValue { storage: PINNED, ..*v } } else { *v });
            continue;
        }
        let id = match toast {
            Some(_) => ids.next().and_then(|n| u32::try_from(n).ok()).and_then(|n| n.checked_add(FIRST_NORMAL_OID - 1)),
            None => Some(0),
        };
        let (Some(id), Ok(attnum)) = (id, u16::try_from(i + 1)) else { return Err(too_many_values(td)) };
        let lz4 = method_of(ex, td, i) == Compression::Lz4;
        values.push(LongValue { attnum, id, storage: storage_of(ex, &columns[i]), lz4, compressed: false });
    }
    if !values.is_empty() {
        ex.txn().note_long_values();
    }
    if new > 0 && toast.is_some() {
        lock_toast(ex, td.oid)?;
    }
    Ok(values)
}

/// The method for new values of the column with index `i`.
fn method_of(ex: &Executor, td: &TableDesc, i: usize) -> Compression {
    let default = || ex.se().guc.get("default_toast_compression").and_then(|name| Compression::from_name(&name));
    td.cols.get(i).and_then(|c| c.compression).or_else(default).unwrap_or_default()
}

fn storage_of(ex: &Executor, column: &StoredColumn) -> u8 {
    let of_type = || ex.se().env.type_info(column.ty.oid).map_or(b'x', |t| t.storage);
    column.storage.unwrap_or_else(of_type)
}

fn too_many_values(td: &TableDesc) -> PgError {
    PgError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("table \"{}\" has no unused identifier for a value stored out of line", td.name),
    )
}

/// The columns as they were when a row with these long values was written.
/// The storage of a [`LongValue`] that stays out of line though the row fits (see [`with_kept_values`]).
pub(crate) const PINNED: u8 = b'p';

/// The columns as they were when a row with these long values was written. A value recorded as [`PINNED`]
/// is out of line already, and its storage is that of the column now.
pub(crate) fn columns_as_written(columns: &[StoredColumn], values: &[LongValue]) -> Vec<StoredColumn> {
    let mut columns = columns.to_vec();
    for v in values {
        if let Some(c) = (v.attnum as usize).checked_sub(1).and_then(|i| columns.get_mut(i)) {
            c.storage = (v.storage != PINNED).then_some(v.storage);
            c.pinned = v.storage == PINNED;
            c.compression = if v.lz4 { Compression::Lz4 } else { Compression::Pglz };
            c.compressed = v.compressed;
        }
    }
    columns
}

/// The `chunk_id` of the value of column `attnum`. Rows of older files have none stored; theirs are
/// counted from the other end of the range.
fn chunk_id(td: &TableDesc, rowid: u64, attnum: usize, values: &[LongValue]) -> Result<Oid> {
    if let Some(v) = values.iter().find(|v| v.attnum as usize == attnum && v.id != 0) {
        return Ok(v.id);
    }
    unstored_chunk_id(rowid, attnum).ok_or_else(|| too_many_values(td))
}

/// The number of a value by its place alone, so that it outlives changes of the table's columns: the first
/// 64 columns of 16 million rows take the upper quarter of the OIDs, the other columns the quarter below.
fn unstored_chunk_id(rowid: u64, attnum: usize) -> Option<Oid> {
    const QUARTER: u64 = 1 << 30;
    const NARROW: u64 = 64;
    let column = (attnum as u64).checked_sub(1)?;
    let (below, width, column) = match column.checked_sub(NARROW) {
        None => (0, NARROW, column),
        // PG MaxHeapAttributeNumber is 1600.
        Some(wide) => (QUARTER, 1600 - NARROW, wide),
    };
    let n = rowid.saturating_sub(1).checked_mul(width)?.checked_add(column).filter(|n| column < width && *n < QUARTER)?;
    Oid::try_from(u64::from(u32::MAX) - below - n).ok()
}

// ---- the rows of a TOAST table -----------------------------------------------------------------------

/// Sequential scan of a TOAST table: the chunks of the visible rows of its owner, in the order the rows
/// were inserted.
struct ToastScan {
    toast: Oid,
    owner: Oid,
    td: Option<TableDesc>,
    cursor: HeapCursor,
    /// Places the chunks on pages.
    layout: FreeSpaceLayout,
    system: Vec<i16>,
    filter: Option<BoundExpr>,
    chunks: VecDeque<Row>,
    counter: u32,
}

/// The scan of `n` if it reads a TOAST table.
pub(crate) fn build_scan(n: &VirtualScan, b: &BuildCtx) -> Result<Option<Box<dyn RowSource>>> {
    let Some(owner) = b.cx.se.env.snapshot().toast_owner(n.table.oid).map(|r| r.oid) else { return Ok(None) };
    crate::perm::require_relation_privilege_as(
        &b.cx.se,
        n.table.oid,
        pgarbor_catalog::model::common::acl_mode::SELECT,
        &[],
        n.table.check_as,
    )?;
    // The rows of a catalog are made when it is read, so its long values have no chunks. Only `pg_statistic`,
    // `pg_proc` and `pg_rewrite` keep some out of line in PostgreSQL from the start; the other TOAST tables of
    // a new database are empty.
    if [2619, 1255, 2618].contains(&owner) {
        return Err(PgError::unimplemented("CAT-49", "reading the TOAST table of a system catalog"));
    }
    // Chunk positions are those of the visible values alone. PostgreSQL keeps those of removed values
    // until a rewrite, so after a DELETE or UPDATE of the owner they are not known.
    if n.system.contains(&CTID) && crate::heap_space::has_records(b.cx, owner)? {
        return Err(PgError::unimplemented("CAT-49", "ctid of a TOAST table after rows of its table were removed"));
    }
    if n.system.iter().any(|a| !matches!(*a, CTID | XMAX)) {
        return Err(PgError::unimplemented("CAT-49", "xmin, cmin and cmax of a TOAST table"));
    }
    Ok(Some(Box::new(ToastScan {
        toast: n.table.oid,
        owner,
        td: None,
        cursor: HeapCursor::for_query(owner),
        layout: FreeSpaceLayout::default(),
        system: n.system.clone(),
        filter: n.filter.clone(),
        chunks: VecDeque::new(),
        counter: 0,
    })))
}

impl ToastScan {
    /// Cut the values of one row that are stored out of line into chunks.
    fn cut(&mut self, ex: &Executor, td: &TableDesc, rowid: u64, row: &[Datum]) -> Result<()> {
        let written = std::mem::take(&mut self.cursor.long_values);
        let columns = columns_as_written(&stored_columns(td), &written);
        let (_, values) = stored_values(&ex.se().env, &columns, row)?;
        let mut moved: Vec<(usize, usize, StoredValue)> =
            values.into_iter().enumerate().filter_map(|(i, v)| v.and_then(|v| v.external.map(|nth| (nth, i, v)))).collect();
        moved.sort_by_key(|(nth, _, _)| *nth);
        for (_, i, value) in moved {
            let id = chunk_id(td, rowid, i + 1, &written)?;
            let bytes = match value.compressed {
                Some(bytes) => bytes,
                None => row.get(i).map_or(Ok(None), |d| varlena::content(&ex.se().env, d))?.ok_or_else(|| {
                    let ty = columns.get(i).map_or(0, |c| c.ty.oid);
                    let name = pgarbor_types::names::format_type(&ex.se().env, ty, -1).unwrap_or_else(|_| ty.to_string());
                    PgError::unimplemented("CAT-49", format!("the stored bytes of type {name}"))
                })?,
            };
            for ((seq, chunk), size) in bytes.chunks(TOAST_CHUNK).enumerate().zip(chunk_tuples(bytes.len())) {
                let seq = i32::try_from(seq).map_err(|_| PgError::internal("value of too many chunks"))?;
                let mut out = vec![Datum::Oid(id), Datum::Int4(seq), Datum::Bytea(chunk.to_vec())];
                let (block, offset) = self.layout.place(size);
                for attr in &self.system {
                    out.push(match *attr {
                        CTID => Datum::Int8(i64::from(block) << 16 | i64::from(offset)),
                        _ => Datum::Oid(0),
                    });
                }
                self.chunks.push_back(out);
            }
        }
        Ok(())
    }
}

impl RowSource for ToastScan {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let td = match self.td.take() {
            Some(td) => td,
            None => {
                let name = ex.se().env.snapshot().relation(self.toast).map(|r| r.name.clone()).unwrap_or_default();
                crate::node_scan::lock_scan_relation(ex, self.owner, &name)?;
                build_table_desc(ex.se(), self.owner)?
            }
        };
        let found = loop {
            ex.tick(&mut self.counter)?;
            if let Some(chunk) = self.chunks.pop_front() {
                if eval_opt_qual(ex, &self.filter, &chunk)? {
                    break Some(chunk);
                }
                continue;
            }
            match self.cursor.next(ex, &td, None)? {
                Some((rowid, row)) => self.cut(ex, &td, rowid, &row)?,
                None => break None,
            }
        };
        self.td = Some(td);
        Ok(found)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.cursor.reset();
        self.chunks.clear();
        self.layout = FreeSpaceLayout::default();
        Ok(())
    }
}

// ---- what the functions tell -------------------------------------------------------------------------

/// `attnum` of the slot that says how a row keeps its values, next to the system columns of a scan. No
/// query can name it: the planner adds it for the functions below.
pub(crate) const STORED_FORMS: i16 = pgarbor_plan::STORED_FORMS_ATTNUM;

/// Fill in the [`STORED_FORMS`] slot of a scanned row, a `bytea` of [`FACT`]s, whose last slots are the columns `system`.
pub(crate) fn add_stored_forms(ex: &mut Executor, row: &mut Row, td: &TableDesc, rowid: u64, system: &[i16]) -> Result<()> {
    let Some(at) = system.iter().position(|a| *a == STORED_FORMS) else { return Ok(()) };
    let Some(stored) = rowstore::get_stored(ex, td.oid, rowid)? else { return Ok(()) };
    let values = RowHeader::long_values(&stored)?;
    let whole = rowstore::decode_row(td, &stored, None)?;
    let (_, forms) = stored_values(&ex.se().env, &columns_as_written(&stored_columns(td), &values), &whole)?;
    let mut facts = Vec::with_capacity(FACT * forms.len());
    for (i, form) in forms.into_iter().enumerate() {
        let (size, method, id) = match form {
            None => (-1, 0, 0),
            Some(StoredValue { size, external, compressed }) => {
                let id = if external.is_some() { chunk_id(td, rowid, i + 1, &values)? } else { 0 };
                // The length word names the method.
                let method = match compressed.as_deref() {
                    Some([_, _, _, high, ..]) if high >> 6 == 1 => b'l',
                    Some(_) => b'p',
                    None => 0,
                };
                (i32::try_from(size).unwrap_or(i32::MAX), method, id)
            }
        };
        facts.extend_from_slice(&size.to_le_bytes());
        facts.push(method);
        facts.extend_from_slice(&id.to_le_bytes());
    }
    let slot = (row.len() + at).checked_sub(system.len()).and_then(|i| row.get_mut(i));
    *slot.ok_or_else(|| PgError::internal("stored forms slot out of the row"))? = Datum::Bytea(facts);
    Ok(())
}

/// Bytes per column in a [`STORED_FORMS`] slot: size (-1 for NULL), `attcompression` or 0, `chunk_id` or 0.
const FACT: usize = 4 + 1 + 4;

/// `pg_column_size`, `pg_column_compression` or `pg_column_toast_chunk_id` (`func`) of column `attnum`,
/// from the [`STORED_FORMS`] of its row.
pub(crate) fn column_fact(func: Oid, forms: &Datum, attnum: &Datum) -> Result<Datum> {
    let facts = match (forms, attnum) {
        (Datum::Bytea(facts), Datum::Int2(n)) => usize::try_from(n - 1).ok().and_then(|i| facts.chunks_exact(FACT).nth(i)),
        // The row is the missing side of an outer join.
        (Datum::Null, _) => return Ok(Datum::Null),
        _ => None,
    };
    let Some(&[s0, s1, s2, s3, method, i0, i1, i2, i3]) = facts else {
        return Err(PgError::internal("stored forms without the column"));
    };
    let (size, id) = (i32::from_le_bytes([s0, s1, s2, s3]), Oid::from_le_bytes([i0, i1, i2, i3]));
    Ok(match func {
        pgarbor_plan::PG_COLUMN_SIZE if size >= 0 => Datum::Int4(size),
        pgarbor_plan::PG_COLUMN_COMPRESSION => {
            Compression::from_char(method).map_or(Datum::Null, |c| Datum::Text(c.name().into()))
        }
        pgarbor_plan::PG_COLUMN_TOAST_CHUNK_ID if id != 0 => Datum::Oid(id),
        _ => Datum::Null,
    })
}

#[cfg(test)]
mod unstored_tests {
    use super::unstored_chunk_id;

    #[test]
    fn numbers_depend_on_the_row_and_column_only_and_do_not_collide() {
        assert_eq!(unstored_chunk_id(1, 1), Some(u32::MAX));
        assert_eq!(unstored_chunk_id(2, 1), Some(u32::MAX - 64));
        assert_eq!(unstored_chunk_id(1, 65), Some(u32::MAX - (1 << 30)));
        assert_eq!(unstored_chunk_id(1 << 24, 64), Some(u32::MAX - (1 << 30) + 1));
        assert_eq!(unstored_chunk_id((1 << 24) + 1, 1), None);
        assert!(unstored_chunk_id(1 << 19, 1600).is_some_and(|id| id >= 1 << 31));
    }
}
