//! Writing statistics (amendment `pgarbor-catalog-statistics-writes`): the caller holds the lock of the
//! table and nothing else. The lock of the schema is not taken and the catalog keeps its version.

use std::sync::Arc;

use pgarbor_catalog::model::{CatalogObject, RelationStats};
use pgarbor_catalog::persist::{codec, stats};
use pgarbor_common::{KvRead, Oid, Result};

use crate::context::ExecContext;
use crate::ddl_driver::LatestCatalog;

/// The statistics of `table` as committed now, with what this transaction wrote.
pub(crate) fn latest(cx: &ExecContext, table: Oid) -> Result<Option<Arc<RelationStats>>> {
    let indexes = cx.se.env.snapshot().indexes_of(table);
    stats::read_table_stats(&LatestCatalog { txn: &*cx.txn }, table, indexes.iter().map(|i| i.oid))
}

/// Whether another session changed the statistics of `table` since the statement's snapshot, which the caller
/// cannot have seen before it held the lock. The bytes are compared: a histogram may hold NaN.
pub(crate) fn moved_on(cx: &ExecContext, table: Oid) -> Result<bool> {
    let key = stats::stats_key(table);
    Ok(LatestCatalog { txn: &*cx.txn }.get(&key)? != cx.txn.get(&key)?)
}

/// Change the statistics of `table`, creating the row when there is none.
pub(crate) fn store(cx: &mut ExecContext, table: Oid, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
    write(cx, table, true, f)
}

/// [`store`] that creates no row for a change which leaves a new one as it was.
pub(crate) fn change(cx: &mut ExecContext, table: Oid, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
    write(cx, table, false, f)
}

/// `f` is applied to the latest row, never to the one of the statement's snapshot: the table may have been
/// analyzed while the statement waited for its lock, which does not start it again.
fn write(cx: &mut ExecContext, table: Oid, create: bool, f: impl FnOnce(&mut RelationStats)) -> Result<()> {
    let old = latest(cx, table)?;
    let base = old
        .as_deref()
        .cloned()
        .or_else(|| pgarbor_catalog::builtin::system_statistics::system_relation_stats(table).cloned())
        .unwrap_or_else(|| RelationStats::new(table));
    let mut new = base.clone();
    f(&mut new);
    if old.as_deref() == Some(&new) || (!create && old.is_none() && new == base) {
        return Ok(());
    }
    let encode = |row: &RelationStats| codec::encode_object(&CatalogObject::Stats(Arc::new(row.clone())));
    let is_index = |oid| cx.se.env.snapshot().data().indexes.contains_key(&oid);
    for (index, row) in stats::index_size_rows(old.as_deref(), &new, is_index) {
        match row {
            Some(row) => cx.txn.put_fresh(&stats::stats_key(index), &encode(&row)?)?,
            None => cx.txn.delete_fresh(&stats::stats_key(index))?,
        }
    }
    let bytes = encode(&new)?;
    let stamp = crate::ddl_driver::next_stamp(cx.txn.txn_id());
    cx.txn.put_fresh(&stats::stats_key(table), &bytes)?;
    cx.txn.put_fresh(&stats::own_stats_stamp_key(), &stamp.to_be_bytes())?;
    let snapshot = cx.se.env.snapshot().with_statistics(new, stamp);
    cx.set_catalog_snapshot(snapshot);
    Ok(())
}
