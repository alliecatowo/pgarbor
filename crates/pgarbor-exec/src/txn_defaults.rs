//! Shared types and default method bodies for [`ExecTxn`].
use std::ops::{Bound, Range};

use pgarbor_common::{KvIter, PgError, RelId, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::overlay::ReadView;
use pgarbor_core::versions::NewRows;
use pgarbor_core::WaitPolicy;

use super::ExecTxn;

/// Answer of [`ExecTxn::lock_and_read_latest`].
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LatestRead {
    /// The key is locked by this transaction now. `value` is the LATEST COMMITTED value merged with
    /// this transaction's own pending write (own write wins); `None` = the key does not exist.
    /// `changed` = the latest committed value differs from what this statement's snapshot sees (a
    /// concurrent transaction committed a change to this key): READ COMMITTED callers re-evaluate
    /// against `value` (EvalPlanQual), REPEATABLE READ / SERIALIZABLE never get `changed = true`
    /// (the call fails with 40001 `could not serialize access due to concurrent update`/`delete`),
    /// except with `ForKeyShare`: whether the change matters depends on the row's key.
    Locked { value: Option<Vec<u8>>, changed: bool },
    /// `WaitPolicy::NoWait` / `SkipLocked` and another transaction holds the lock.
    NotAvailable,
}

/// The first slot no version has had, the slots known to be empty, and those of versions of running
/// transactions with their bytes (core `Txn::begin_free_slots`).
pub type FreeSlots = (u64, Vec<Range<u64>>, Vec<(Range<u64>, u32)>);

/// The transaction as the executor sees it (module docs). Object-safe; `KvWrite` is a supertrait so
/// `&mut dyn ExecTxn` can be passed wherever `&mut dyn KvWrite` is expected (catalog code).
// CONTRACT
/// Callback for zero-allocation raw key/value range visitors.
pub type RawVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;

pub(super) fn alloc_rows<T: ExecTxn + ?Sized>(txn: &mut T, relid: RelId, sizes: &[u32]) -> Result<NewRows> {
    let rowids = txn.alloc_rowids(relid, sizes.len() as u64)?;
    Ok(NewRows { rows: rowids.map(|r| (r, r, false)).collect() })
}

pub(super) fn put_sorted_fresh<T: ExecTxn + ?Sized>(txn: &mut T, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
    for (k, v) in entries {
        txn.put_fresh(&k, &v)?;
    }
    Ok(())
}

pub(super) fn put_sorted_fixed<T: ExecTxn + ?Sized>(
    txn: &mut T,
    key_len: usize,
    val_len: usize,
    bytes: Vec<u8>,
) -> Result<()> {
    let Some(stride) = key_len.checked_add(val_len) else {
        return Err(PgError::internal("fixed sorted run stride overflow"));
    };
    if stride == 0 || !bytes.len().is_multiple_of(stride) {
        return Err(PgError::internal("invalid fixed sorted run buffer"));
    }
    for chunk in bytes.chunks_exact(stride) {
        txn.put_fresh(&chunk[..key_len], &chunk[key_len..])?;
    }
    Ok(())
}

pub(super) fn put_sorted_packed<T: ExecTxn + ?Sized>(
    txn: &mut T,
    key_offsets: Vec<u32>,
    val_offsets: Vec<u32>,
    keys: Vec<u8>,
    vals: Vec<u8>,
) -> Result<()> {
    if key_offsets.len() != val_offsets.len() {
        return Err(PgError::internal("invalid packed sorted run offsets"));
    }
    for i in 0..key_offsets.len().saturating_sub(1) {
        let k = &keys[key_offsets[i] as usize..key_offsets[i + 1] as usize];
        let v = &vals[val_offsets[i] as usize..val_offsets[i + 1] as usize];
        txn.put_fresh(k, v)?;
    }
    Ok(())
}

pub(super) fn visit_range_in_view<T: ExecTxn + ?Sized>(
    txn: &T,
    view: Option<&ReadView>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    limit: usize,
    f: RawVisitor<'_>,
) -> Result<()> {
    if limit == 0 {
        return Ok(());
    }
    match view {
        Some(view) => {
            for (k, v) in txn.view_scan_vec(view, lower, upper, limit)? {
                if !f(&k, &v)? {
                    break;
                }
            }
            Ok(())
        }
        None => {
            let mut seen = 0usize;
            txn.visit_range(lower, upper, &mut |k, v| {
                seen += 1;
                if !f(k, v)? {
                    return Ok(false);
                }
                Ok(seen < limit)
            })
        }
    }
}

pub(super) fn count_prefix_range<T: ExecTxn + ?Sized>(txn: &T, start: &[u8], end: &[u8]) -> Result<u64> {
    let mut count = 0u64;
    for item in txn.scan(Bound::Included(start), Bound::Excluded(end))? {
        let _ = item?;
        count += 1;
    }
    Ok(count)
}

pub(super) fn scan_limit<T: ExecTxn + ?Sized>(
    txn: &T,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    limit: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let it: KvIter<'_> = txn.scan(lower, upper)?;
    it.take(limit).collect()
}

pub(super) fn scan_rev_limit<T: ExecTxn + ?Sized>(
    txn: &T,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    limit: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let it: KvIter<'_> = txn.scan_rev(lower, upper)?;
    it.take(limit).collect()
}

pub(super) fn lock_and_read_latest<T: ExecTxn + ?Sized>(
    txn: &mut T,
    key: &[u8],
    mode: LockMode,
    policy: WaitPolicy,
) -> Result<LatestRead> {
    let read = txn.lock_current(key, mode, policy)?;
    match &read {
        LatestRead::Locked { value, changed: true } if !txn.isolation().uses_statement_snapshot() => {
            Err(if value.is_some() {
                pgarbor_core::error::serialization_concurrent_update()
            } else {
                pgarbor_core::error::serialization_concurrent_delete()
            })
        }
        _ => Ok(read),
    }
}

pub(super) fn speculative_end(keep: bool) -> Result<()> {
    if keep {
        Ok(())
    } else {
        Err(PgError::internal("this transaction cannot take back a speculative insertion"))
    }
}

pub(super) fn write_if_unchanged<T: ExecTxn + ?Sized>(
    txn: &mut T,
    key: &[u8],
    value: Option<&[u8]>,
) -> Result<()> {
    match value {
        Some(value) => txn.put(key, value),
        None => txn.delete(key).map(drop),
    }
}
