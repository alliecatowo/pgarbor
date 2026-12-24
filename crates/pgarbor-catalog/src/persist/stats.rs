//! Reading statistics rows one by one, and their stamp (amendment `pgarbor-catalog-statistics-writes`).

use super::{codec, keys};
use crate::model::stats::IndexStats;
use crate::model::{CatalogObject, ObjKind, RelationStats};
use pgarbor_common::{KvRead, Oid, PgError, Result};
use std::ops::Bound;
use std::sync::Arc;

pub use pgarbor_common::stats_keys::{is_stats_key, is_stats_row_key, stats_stamp_key, own_stats_stamp_key};

/// The key of the statistics row of `relation`.
pub fn stats_key(relation: Oid) -> Vec<u8> {
    keys::object_key(ObjKind::Stats, relation)
}

/// The statistics of `relation` as `kv` shows them.
pub fn read_stats(kv: &dyn KvRead, relation: Oid) -> Result<Option<Arc<RelationStats>>> {
    let key = stats_key(relation);
    let Some(bytes) = kv.get(&key)? else { return Ok(None) };
    match codec::decode_object(ObjKind::Stats, &key, &bytes)? {
        CatalogObject::Stats(s) => Ok(Some(s)),
        _ => Err(PgError::internal("a statistics key holds another object")),
    }
}

// The size of an index is also a row of its own, under the OID of the index: indexes of one table are built at
// the same time, under locks that let each other through, and no build may drop what another has recorded by
// writing the row of the table. That row of the index's own is the one that counts.

/// The row of `table`, when `own` is the row of its index `index`.
pub(crate) fn put_index_size(table: &mut RelationStats, index: Oid, own: &RelationStats) {
    match table.indexes.iter_mut().find(|i| i.index == index) {
        Some(i) => (i.pages, i.tuples) = (own.pages, own.tuples),
        None => table.indexes.push(IndexStats { index, pages: own.pages, tuples: own.tuples, columns: Vec::new() }),
    }
}

/// The statistics of `table`, whose indexes are `indexes`, as `kv` shows them.
pub fn read_table_stats(kv: &dyn KvRead, table: Oid, indexes: impl Iterator<Item = Oid>) -> Result<Option<Arc<RelationStats>>> {
    let mut stats = read_stats(kv, table)?;
    for index in indexes {
        if let Some(own) = read_stats(kv, index)? {
            put_index_size(Arc::make_mut(stats.get_or_insert_with(|| Arc::new(RelationStats::new(table)))), index, &own);
        }
    }
    Ok(stats)
}

/// The rows of their own that change when the row of a table goes from `old` to `new`: the row to write, or
/// `None` for one to delete. `is_index` leaves out what has no catalog object, the index of a TOAST table.
pub fn index_size_rows(
    old: Option<&RelationStats>,
    new: &RelationStats,
    is_index: impl Fn(Oid) -> bool,
) -> Vec<(Oid, Option<RelationStats>)> {
    let size = |row: Option<&RelationStats>, index| row.and_then(|r| r.index(index)).map(|i| (i.pages, i.tuples.to_bits()));
    let written = new.indexes.iter().filter(|i| size(old, i.index) != size(Some(new), i.index)).map(|i| {
        let mut own = RelationStats::new(i.index);
        (own.pages, own.tuples) = (i.pages, i.tuples);
        (i.index, Some(own))
    });
    let gone = old.into_iter().flat_map(|old| &old.indexes).filter(|i| new.index(i.index).is_none()).map(|i| (i.index, None));
    written.chain(gone).filter(|(index, _)| is_index(*index)).collect()
}

/// The stamps of the statistics: of the last committed change, and of the reader's own uncommitted ones.
/// Each is 0 before the first change.
pub fn read_stats_stamp(kv: &dyn KvRead) -> Result<(u64, u64)> {
    // The keys are neighbors, and every statement reads them: one scan, not two descents of the tree.
    let (committed, own) = (stats_stamp_key(), own_stats_stamp_key());
    let mut stamps = (0, 0);
    for row in kv.scan(Bound::Included(&committed), Bound::Included(&own))? {
        let (key, bytes) = row?;
        let bytes: [u8; 8] = bytes.as_slice().try_into().map_err(|_| PgError::internal("malformed statistics stamp"))?;
        let stamp = if key == own { &mut stamps.1 } else { &mut stamps.0 };
        *stamp = u64::from_be_bytes(bytes);
    }
    Ok(stamps)
}
