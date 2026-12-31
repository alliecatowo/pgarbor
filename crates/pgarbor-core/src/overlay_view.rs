//! Undo records, [`ReadView`] before-image tracking, and overlay lookup/range helpers.

use crate::txn::TxnSnapshot;
use pgarbor_storage::batch::SortedRun;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

// CONTRACT
/// Position in the undo log.
pub type OverlayMark = usize;

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoRecord {
    pub key: Vec<u8>,
    /// Previous overlay entry: `None` = absent; `Some(None)` = tombstone; `Some(Some(v))` = value.
    pub prev: Option<Option<Vec<u8>>>,
}

/// What a [`ReadView`] remembers about one key written since it was opened.
#[derive(Clone, Debug, Default)]
pub(super) struct Before {
    /// Previous overlay entry (same encoding as [`UndoRecord::prev`]).
    pub(super) entry: Option<Option<Vec<u8>>>,
    /// Writes since the view was opened that have not been rolled back.
    pub(super) writes: u64,
}

pub(super) type BeforeImages = BTreeMap<Vec<u8>, Before>;

/// The overlay as it was when the view was opened: a statement's snapshot of its own transaction's
/// writes (PostgreSQL's command id). The overlay holds views weakly, so dropping the last clone
/// ends the view.
#[derive(Clone, Debug, Default)]
pub struct ReadView {
    pub(super) images: Arc<Mutex<BeforeImages>>,
    /// The committed tree the view reads; `None` = the transaction's current snapshot.
    pub(crate) base: Option<Arc<TxnSnapshot>>,
    /// Tells other sessions that the snapshot is still in use.
    pub(crate) mark: Option<Arc<crate::session::CursorMark>>,
}

impl ReadView {
    pub(super) fn before(&self) -> MutexGuard<'_, BeforeImages> {
        // A panic while the lock is held cannot leave the map half updated.
        self.images.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The view keeps the snapshot it was opened under: that of an earlier statement, perhaps.
    pub fn is_pinned(&self) -> bool {
        self.base.is_some()
    }

    /// Whether the transaction wrote `key` after this view was opened, rolled-back writes aside. A
    /// write counts even when it stored the value the key already had.
    pub fn written(&self, key: &[u8]) -> bool {
        self.before().get(key).is_some_and(|b| b.writes > 0)
    }
}

pub(super) fn is_in_deleted_ranges(ranges: &[(Vec<u8>, Vec<u8>)], key: &[u8]) -> bool {
    ranges.iter().any(|(s, e)| key >= s.as_slice() && key < e.as_slice())
}

pub(super) fn coalesce_ranges(ranges: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    if ranges.len() < 2 {
        return;
    }
    ranges.sort_unstable();
    let mut write = 0usize;
    for i in 1..ranges.len() {
        if ranges[i].0 <= ranges[write].1 {
            if ranges[i].1 > ranges[write].1 {
                let end = ranges[i].1.clone();
                ranges[write].1 = end;
            }
        } else {
            write += 1;
            if write != i {
                ranges.swap(write, i);
            }
        }
    }
    ranges.truncate(write + 1);
}

pub(super) fn get_from<'a>(
    map: &'a BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    sorted_runs: &'a [SortedRun],
    range_deletes: &[(Vec<u8>, Vec<u8>)],
    key: &[u8],
) -> Option<Option<&'a [u8]>> {
    if let Some(v) = map.get(key) {
        return Some(v.as_deref());
    }
    for run in sorted_runs.iter().rev() {
        if run.first_key().is_some_and(|f| key >= f)
            && run.last_key().is_some_and(|l| key <= l)
            && let Ok(i) = run.binary_search_key(key)
        {
            return Some(Some(run.val_at(i)));
        }
    }
    if is_in_deleted_ranges(range_deletes, key) {
        return Some(None);
    }
    None
}
