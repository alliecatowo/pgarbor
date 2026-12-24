//! Uncommitted items that transactions show to each other (the role of PG's index entries of
//! in-progress rows). A writer announces what it wrote under a key; others read the announcements of
//! transactions that have not ended. Whether an item is still current is for the reader to judge,
//! normally by the lock its writer holds on it.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::locks::LockTag;
use crate::types::SubXactId;
use pgarbor_common::TxnId;

#[derive(Debug)]
struct Entry {
    subxact: SubXactId,
    item: u64,
    value: Arc<[u8]>,
}

type ByTxn = HashMap<TxnId, Vec<Entry>>;

#[derive(Default, Debug)]
pub(crate) struct Announcements(Mutex<HashMap<LockTag, ByTxn>>);

impl Announcements {
    fn map(&self) -> MutexGuard<'_, HashMap<LockTag, ByTxn>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces what `txn` announced for `item` in the same subtransaction; an older
    /// subtransaction's value stays, for a rollback to return to.
    pub(crate) fn add(&self, key: LockTag, txn: TxnId, subxact: SubXactId, item: u64, value: Vec<u8>) {
        let mut map = self.map();
        let entries = map.entry(key).or_default().entry(txn).or_default();
        if let Some(last) = entries.iter_mut().rev().find(|e| e.item == item && e.subxact == subxact) {
            last.value = value.into();
        } else {
            entries.push(Entry { subxact, item, value: value.into() });
        }
    }

    /// The `(item, value)` pairs announced under `key` by transactions other than `txn`.
    /// What `txn` announced, as `(key, subtransaction, item, value)`.
    pub(crate) fn of(&self, txn: TxnId) -> Vec<(LockTag, SubXactId, u64, Vec<u8>)> {
        let map = self.map();
        let mut out = Vec::new();
        for (tag, by_txn) in map.iter() {
            for e in by_txn.get(&txn).into_iter().flatten() {
                out.push((tag.clone(), e.subxact, e.item, e.value.to_vec()));
            }
        }
        out
    }

    pub(crate) fn others(&self, key: &LockTag, txn: TxnId) -> Vec<(u64, Arc<[u8]>)> {
        let map = self.map();
        let Some(by_txn) = map.get(key) else { return Vec::new() };
        by_txn.iter().filter(|(t, _)| **t != txn).flat_map(|(_, es)| es.iter().map(|e| (e.item, e.value.clone()))).collect()
    }

    /// Drop what `txn` announced under `key` in subtransaction `from` and later ones.
    pub(crate) fn forget(&self, key: &LockTag, txn: TxnId, from: SubXactId) {
        let mut map = self.map();
        let Some(by_txn) = map.get_mut(key) else { return };
        if let Some(entries) = by_txn.get_mut(&txn) {
            entries.retain(|e| e.subxact < from);
            if entries.is_empty() {
                by_txn.remove(&txn);
            }
        }
        if by_txn.is_empty() {
            map.remove(key);
        }
    }
}
