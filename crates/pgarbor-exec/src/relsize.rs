//! `pg_relation_size` and friends: the pages PostgreSQL would use for the rows this transaction sees.
//!
//! PGArbor keeps rows in one shared tree, so no relation owns pages. The size is the page layout that
//! ANALYZE also uses for `pg_class.relpages` (`pgarbor_types::physical`), computed from the stored rows:
//! every call reads the whole relation. Two differences from PostgreSQL follow from the storage model:
//! deleted and replaced row versions take no space here, and there are no free-space or visibility maps.
use pgarbor_catalog::model::{GeneratedKind, RelKind};
use pgarbor_catalog::session::SizeKind;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{btree_pages, needs_toast_table, toast_pages, toasted_size, HeapLayout, PAGE_SIZE};
use pgarbor_types::TypeId;
use std::ops::Bound;

use crate::context::SessionEnv;
use crate::index_key::index_prefix;
use crate::rowstore::{decode_row, row_key};
use crate::tabledesc::build_table_desc;
use crate::txn::ExecTxn;

/// Size in bytes of relation `oid`.
pub fn relation_size(se: &SessionEnv, txn: &dyn ExecTxn, oid: Oid, kind: SizeKind) -> Result<i64> {
    let snap = se.env.snapshot();
    let main = !matches!(kind, SizeKind::Indexes);
    if let Some(index) = snap.index(oid) {
        return if main { bytes(index_pages(se, txn, index.oid)?) } else { Ok(0) };
    }
    if snap.sequence(oid).is_some() {
        return if main { bytes(1) } else { Ok(0) };
    }
    let Some(rel) = snap.relation(oid) else {
        return Err(PgError::unimplemented("TYP-42", "the size of a system relation"));
    };
    if !matches!(rel.kind, RelKind::Table | RelKind::MatView) {
        return Ok(0);
    }
    let mut pages = 0;
    if main {
        let (heap, toast) = table_pages(se, txn, oid)?;
        pages += heap;
        if !matches!(kind, SizeKind::Relation) {
            pages += toast;
        }
    }
    if matches!(kind, SizeKind::Indexes | SizeKind::Total) {
        for index in snap.indexes_of(oid) {
            pages += index_pages(se, txn, index.oid)?;
        }
    }
    bytes(pages)
}

fn bytes(pages: u64) -> Result<i64> {
    pages
        .checked_mul(PAGE_SIZE as u64)
        .and_then(|n| i64::try_from(n).ok())
        .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
}

/// Every entry under `prefix`, with cancellation checks.
fn for_each_entry(txn: &dyn ExecTxn, prefix: &[u8], f: &mut dyn FnMut(&[u8], &[u8]) -> Result<()>) -> Result<()> {
    let end = prefix_upper_bound(prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    for (n, entry) in txn.scan(Bound::Included(prefix), upper)?.enumerate() {
        if n % 1024 == 0 {
            txn.check_interrupts()?;
        }
        let (key, value) = entry?;
        f(&key, &value)?;
    }
    Ok(())
}

/// Heap pages of a table, and the pages of the TOAST table PostgreSQL would keep beside it.
fn table_pages(se: &SessionEnv, txn: &dyn ExecTxn, oid: Oid) -> Result<(u64, u64)> {
    let td = build_table_desc(se, oid)?;
    let types: Vec<TypeId> = td.cols.iter().map(|c| c.ty).collect();
    let mut heap = HeapLayout::new(100);
    let mut moved = Vec::new();
    for_each_entry(txn, &row_key(oid, 0)[..4], &mut |_, value| {
        let row = decode_row(&td, value, None)?;
        let (size, out_of_line) = toasted_size(&se.env, &types, &row)?;
        heap.place(size);
        moved.extend(out_of_line);
        Ok(())
    })?;
    let stored: Vec<(TypeId, Option<u8>)> = match se.env.snapshot().relation(oid) {
        Some(rel) => rel
            .columns
            .iter()
            .filter(|c| !c.dropped && c.generated != Some(GeneratedKind::Virtual))
            .map(|c| (c.type_id, c.storage))
            .collect(),
        None => Vec::new(),
    };
    let toast = if needs_toast_table(&se.env, td.cols.len(), &stored)? { toast_pages(&moved) } else { 0 };
    Ok((u64::from(heap.pages()), toast))
}

/// Pages of a btree over the entries of index `oid`. A partitioned index has no entries and no pages.
fn index_pages(se: &SessionEnv, txn: &dyn ExecTxn, oid: Oid) -> Result<u64> {
    let snap = se.env.snapshot();
    let Some(index) = snap.index(oid) else { return Ok(0) };
    if snap.relation(index.table).is_some_and(|t| t.kind == RelKind::PartitionedTable) {
        return Ok(0);
    }
    let (mut entries, mut width) = (0u64, 0u64);
    for_each_entry(txn, &index_prefix(oid), &mut |key, _| {
        entries += 1;
        width += key.len() as u64;
        Ok(())
    })?;
    // An entry key is the index OID, one tag byte per column, the column values, and the row id unless
    // the index is unique.
    let overhead = 4 + index.keys.len() as u64 + if index.unique { 0 } else { 8 };
    let key_size = (width / entries.max(1)).saturating_sub(overhead);
    Ok(u64::from(btree_pages(entries, usize::try_from(key_size).unwrap_or(usize::MAX / 2))))
}
