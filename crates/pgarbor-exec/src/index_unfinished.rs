//! The indexes of a table that a concurrent build is not done with (`concurrent_index`), as writers of
//! the table see them (`TableDesc::unfinished`).
//!
//! Between the build and the check that follows it, such an index is wrong about the rows that changed
//! meanwhile. Some have no entry, and some entries are *stale*: they say what a row was. So, unlike
//! `index_maint` with a finished index, a writer here
//! * stores every entry of the new row image, not only those its change touches;
//! * removes the entries of the old image whether it finds them or not, because the check may be about to
//!   add them. It leaves a unique key alone that another row has by now;
//! * takes a unique key from the row an entry names if that row does not have the key any more, as
//!   PostgreSQL does when it finds the heap tuple of an index entry dead.
//!
//! A duplicate of a row without entry goes unnoticed here and is found by the check.
//!
//! ## Deferrable unique indexes
//! The copy REINDEX CONCURRENTLY makes of one is deferrable too, but no constraint names it, so nobody
//! queues a recheck of its suffixed entries (`index_maint`, "Deferrable unique indexes"). They are
//! settled together with the recheck of the index it was copied from (`Index::checked_with`): a key that
//! has another row there has one here. The recheck of another constraint leaves them alone. The same link
//! leads from the index that was swapped out to the one that has its constraint now.
use std::ops::Bound;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::Datum;

use crate::index_key::{self, rowid_of_entry_value, with_rowid};
use crate::index_maint::taken_key;
use crate::index_method::{self, compared};
use crate::rowstore::{decode_row, row_key, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::{kv_scan_vec, LatestRead};

/// An entry a row has in an index of any access method.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    /// The key values when the key is that of a unique index, which rows compete for. Any other key
    /// contains the rowid.
    pub unique: Option<Vec<Datum>>,
}

/// Every entry of row `rowid` with the image `row`.
pub(crate) fn row_entries(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<Vec<Entry>> {
    if index_method::handles(idx) {
        let entries = index_method::row_entries(ex, idx, rowid, row)?;
        return Ok(entries.into_iter().map(|(key, value)| Entry { key, value, unique: None }).collect());
    }
    let entry = index_key::make_entry(ex, idx, rowid, row)?;
    Ok(entry.into_iter().map(|e| Entry { unique: e.probe.map(|_| e.values), key: e.key, value: e.value }).collect())
}

/// Who has a unique key.
#[derive(Debug)]
pub(crate) enum Holder {
    /// No row, or the one that asks. The key is locked now.
    Nobody,
    /// Another row. The key is locked now.
    Row(u64),
    /// That depends on the transaction that holds the lock on this key: wait for it, then ask again.
    Unsettled(Vec<u8>),
}

/// The committed value of `key`, or this transaction's own.
fn latest(ex: &mut Executor, key: &[u8]) -> Result<Option<Vec<u8>>> {
    Ok(ex.txn().latest_scan_vec(Bound::Included(key), Bound::Included(key), 1)?.pop().map(|(_, value)| value))
}

/// Lock `key` and read its latest value. None if another transaction has it locked.
fn lock_latest(ex: &mut Executor, key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
    match ex.txn().lock_and_read_latest(key, LockMode::ForUpdate, WaitPolicy::NoWait) {
        Ok(LatestRead::Locked { value, .. }) => Ok(Some(value)),
        Ok(LatestRead::NotAvailable) => Ok(None),
        // The snapshot of a REPEATABLE READ transaction can be older than an entry the build made. That
        // is no update this transaction missed.
        Err(e) if e.sqlstate == SqlState::SERIALIZATION_FAILURE && ex.txn().holds_key(key) => latest(ex, key).map(Some),
        Err(e) => Err(e),
    }
}

/// Whether row `rowid` has the entry `(key, value)` now. None while a transaction that may have changed
/// the row is unfinished.
fn row_has_entry(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, key: &[u8], value: &[u8]) -> Result<Option<bool>> {
    let at = row_key(td.oid, rowid);
    if !ex.txn().wait_for_key(&at, WaitPolicy::NoWait)? {
        return Ok(None);
    }
    let Some(stored) = latest(ex, &at)? else { return Ok(Some(false)) };
    let row = decode_row(td, &stored, None)?;
    let entries = row_entries(ex, idx, rowid, &row)?;
    Ok(Some(entries.iter().any(|e| e.key == key && (e.unique.is_some() || e.value == value))))
}

/// Who has the unique key `key` of `idx`; row `own` does not count.
pub(crate) fn holder(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, key: &[u8], own: Option<u64>) -> Result<Holder> {
    let held = ex.txn().holds_key(key);
    let Some(value) = lock_latest(ex, key)? else { return Ok(Holder::Unsettled(key.to_vec())) };
    let Some(value) = value else { return Ok(Holder::Nobody) };
    let rowid = rowid_of_entry_value(&value)?;
    if Some(rowid) == own {
        return Ok(Holder::Nobody);
    }
    Ok(match row_has_entry(ex, td, idx, rowid, key, &value)? {
        Some(true) => Holder::Row(rowid),
        Some(false) => Holder::Nobody,
        None => {
            // The transaction to wait for may need the key itself.
            if !held {
                ex.txn().release_key(key)?;
            }
            Holder::Unsettled(row_key(td.oid, rowid).to_vec())
        }
    })
}

/// Wait for the transaction that holds `key`, without the locks an ON CONFLICT probe may have left.
fn wait(ex: &mut Executor, td: &TableDesc, key: &[u8]) -> Result<()> {
    crate::exclusion::release_all(ex, td)?;
    ex.txn().wait_for_key(key, WaitPolicy::Block)?;
    Ok(())
}

/// Bring the unfinished indexes of `td` up to date with a change of row `rowid`: `old` is the stored
/// image, None for a new row; `new` is None for a deleted one.
pub(crate) fn row_changed(ex: &mut Executor, td: &TableDesc, rowid: u64, old: Option<&[Datum]>, new: Option<&[Datum]>) -> Result<()> {
    for idx in &td.unfinished {
        let entries = match new {
            Some(row) => row_entries(ex, idx, rowid, row)?,
            None => Vec::new(),
        };
        if let Some(old) = old {
            remove_old(ex, td, idx, rowid, old, &entries)?;
        }
        for e in &entries {
            match &e.unique {
                Some(values) => claim(ex, td, idx, rowid, e, values)?,
                None => ex.txn().put_fresh(&e.key, &e.value)?,
            }
        }
        if let (Some(row), true, false) = (new, idx.is_compared(), idx.deferrable) {
            check_compared(ex, td, idx, rowid, row)?;
        }
    }
    Ok(())
}

/// Fill an index left behind by a failed build, which has no data, from the rows of the table. Rows that
/// share a unique key are no error: such an index is not valid.
pub(crate) fn refill(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<()> {
    if idx.method == IndexMethod::Brin {
        return index_method::build(ex, td, idx).map(drop);
    }
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        for e in row_entries(ex, idx, rowid, &row)? {
            ex.txn().put_fresh(&e.key, &e.value)?;
        }
    }
    Ok(())
}

/// Remove the entries of the image `old` that are not among `kept`.
fn remove_old(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, old: &[Datum], kept: &[Entry]) -> Result<()> {
    if index_method::handles(idx) {
        for key in index_method::row_entry_keys(ex, idx, rowid, old)? {
            if kept.iter().all(|e| e.key != key) {
                ex.txn().delete_fresh(&key)?;
            }
        }
        return Ok(());
    }
    for e in row_entries(ex, idx, rowid, old)? {
        if kept.iter().any(|k| k.key == e.key) {
            continue;
        }
        if e.unique.is_none() {
            ex.txn().delete_fresh(&e.key)?;
            continue;
        }
        let suffixed = with_rowid(&e.key, rowid);
        if ex.txn().get(&suffixed)?.is_some() {
            ex.txn().delete_fresh(&suffixed)?;
        }
        let mut ticks = 0;
        let value = loop {
            ex.tick(&mut ticks)?;
            match lock_latest(ex, &e.key)? {
                Some(value) => break value,
                None => wait(ex, td, &e.key)?,
            }
        };
        let owner = value.map(|v| rowid_of_entry_value(&v)).transpose()?;
        if owner.is_none_or(|owner| owner == rowid) {
            ex.txn().delete_fresh(&e.key)?;
        }
    }
    Ok(())
}

/// Store the entry `e` of a unique key, or fail with 23505 because another row has the key.
fn claim(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, e: &Entry, values: &[Datum]) -> Result<()> {
    let suffixed = with_rowid(&e.key, rowid);
    if ex.txn().get(&suffixed)?.is_some() {
        // Still to be settled.
        return ex.txn().put_fresh(&suffixed, &e.value);
    }
    let mut ticks = 0;
    loop {
        ex.tick(&mut ticks)?;
        match holder(ex, td, idx, &e.key, Some(rowid))? {
            Holder::Nobody => return ex.txn().put_fresh(&e.key, &e.value),
            Holder::Row(_) if idx.deferrable => return ex.txn().put_fresh(&suffixed, &e.value),
            Holder::Row(_) => return Err(taken_key(ex, td, idx, values)?),
            Holder::Unsettled(key) if idx.deferrable && key == e.key => return ex.txn().put_fresh(&suffixed, &e.value),
            Holder::Unsettled(key) => wait(ex, td, &key)?,
        }
    }
}

/// 23505 if another row has the key of row `rowid` in a unique index with a user comparison function.
pub(crate) fn check_compared(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    if !idx.unique {
        return Ok(());
    }
    match equal_row(ex, td, idx, Some(rowid), row)? {
        Some((_, values)) => Err(taken_key(ex, td, idx, &values)?),
        None => Ok(()),
    }
}

/// Whether row `other` has the entry `(key, value)`, for a probe of a unique index with a user comparison
/// function. Undecided while the transaction that may have changed row `other` is unfinished.
fn entry_count(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, key: &[u8], value: &[u8], other: u64) -> Result<compared::Count> {
    Ok(match row_has_entry(ex, td, idx, other, key, value)? {
        Some(true) => compared::Count::Yes,
        Some(false) => compared::Count::No,
        None => compared::Count::Undecided(row_key(td.oid, other).to_vec()),
    })
}

/// The row other than `own` with the key of `row` in such an index, and the key values.
fn equal_row(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, own: Option<u64>, row: &[Datum]) -> Result<Option<(u64, Vec<Datum>)>> {
    let found = compared::find_equal_that(ex, idx, own, row, &mut |ex, key, value, other| entry_count(ex, td, idx, key, value, other))?;
    Ok(found.map(|(entry, values)| (entry.rowid, values)))
}

/// [`check_compared`] without waiting, for a row whose correction is queued in a batch: `Some(key)` if
/// the transaction that writes `key` decides, so that the caller must commit and wait for it first. Else
/// other writers' checks see `entry`, the one the caller queues, until that commit.
pub(crate) fn compared_undecided(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    rowid: u64,
    row: &[Datum],
    entry: &[u8],
) -> Result<Option<Vec<u8>>> {
    if !idx.unique {
        return Ok(None);
    }
    match compared::find_equal_once(ex, idx, Some(rowid), row, Some(entry), &mut |ex, key, value, other| entry_count(ex, td, idx, key, value, other))? {
        compared::Look::Clear => Ok(None),
        compared::Look::Conflict(_, values) => Err(taken_key(ex, td, idx, &values)?),
        compared::Look::Wait(key) => Ok(Some(key)),
    }
}

/// What the unfinished unique indexes say about a row that INSERT ... ON CONFLICT DO NOTHING proposes.
pub(crate) enum Look<'a> {
    Clear,
    Conflict(&'a IndexDesc, u64),
    /// Wait for this key, holding none of the probe's locks, and probe again.
    Wait(Vec<u8>),
}

/// Look for a row that keeps `row` out of an unfinished unique index. Every such index arbitrates when
/// ON CONFLICT names no target (PG `ExecCheckIndexConstraints`); none can be named.
pub(crate) fn look<'a>(ex: &mut Executor, td: &'a TableDesc, row: &[Datum]) -> Result<Look<'a>> {
    for idx in td.unfinished.iter().filter(|i| i.unique && !i.deferrable) {
        if idx.is_compared() {
            if let Some((rowid, _)) = equal_row(ex, td, idx, None, row)? {
                return Ok(Look::Conflict(idx, rowid));
            }
            continue;
        }
        for e in row_entries(ex, idx, 0, row)?.iter().filter(|e| e.unique.is_some()) {
            match holder(ex, td, idx, &e.key, None)? {
                Holder::Nobody => {}
                Holder::Row(rowid) => return Ok(Look::Conflict(idx, rowid)),
                Holder::Unsettled(key) => return Ok(Look::Wait(key)),
            }
        }
    }
    Ok(Look::Clear)
}

/// The index whose deferred rechecks `index` follows: itself, unless REINDEX CONCURRENTLY made or
/// replaced it.
pub(crate) fn checked_with(ex: &Executor, index: Oid) -> Oid {
    ex.cx.se.env.snapshot().index(index).map(|i| i.checked_with).filter(|&other| other != 0).unwrap_or(index)
}

/// The deferred uniqueness check of row `rowid`, stored as `row` (module docs, "Deferrable unique
/// indexes"), in the unfinished indexes that follow `index`: 23505 if another row has its key, else it
/// becomes the owner of the key.
pub(crate) fn settle(ex: &mut Executor, td: &TableDesc, index: Oid, rowid: u64, row: &[Datum]) -> Result<()> {
    let root = checked_with(ex, index);
    for idx in td.unfinished.iter().filter(|i| i.unique) {
        if checked_with(ex, idx.oid) != root {
            continue;
        }
        if idx.is_compared() {
            check_compared(ex, td, idx, rowid, row)?;
            continue;
        }
        for e in row_entries(ex, idx, rowid, row)? {
            let Some(values) = &e.unique else { continue };
            let own = with_rowid(&e.key, rowid);
            if ex.txn().get(&own)?.is_none() {
                continue;
            }
            let mut ticks = 0;
            let taken = loop {
                ex.tick(&mut ticks)?;
                match holder(ex, td, idx, &e.key, Some(rowid))? {
                    Holder::Nobody => break another_waits(ex, &e.key, &own)?,
                    Holder::Row(_) => break true,
                    Holder::Unsettled(key) => wait(ex, td, &key)?,
                }
            };
            if taken {
                return Err(taken_key(ex, td, idx, values)?);
            }
            ex.txn().delete_fresh(&own)?;
            ex.txn().put_fresh(&e.key, &e.value)?;
        }
    }
    Ok(())
}

/// Whether a suffixed entry other than `own` waits for the unique key `key` too.
fn another_waits(ex: &mut Executor, key: &[u8], own: &[u8]) -> Result<bool> {
    let upper = prefix_upper_bound(key);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    Ok(kv_scan_vec(&*ex.txn(), Bound::Excluded(key), upper, 2)?.iter().any(|(k, _)| k != own))
}

/// The oid of every unfinished index `td` has, for checks by name.
pub(crate) fn is_unfinished(td: &TableDesc, index: Oid) -> bool {
    td.unfinished.iter().any(|i| i.oid == index)
}
