//! What a transaction with one snapshot for all its statements (REPEATABLE READ, SERIALIZABLE) sees of later
//! commits. PostgreSQL reads rows as of that snapshot, but looks relations, columns, types and so on up in the
//! catalog as of now. So a table made meanwhile is there and empty, an added column shows its default, and the
//! old rows of a table that was truncated or written again are gone.
//!
//! [`LaterCatalog`] is that view of the catalog, renewed for each statement. TRUNCATE and the like change
//! rows for every snapshot, which the trees do not tell: the transaction that does it reports it here when it
//! commits ([`StorageChanges`]), as long as there is a transaction that has to know.
use crate::shared_keys;
use crate::types::SubXactId;
use pgarbor_common::rowver::{position_key, positions_key};
use pgarbor_common::{BranchId, CommitSeq, KvIter, Oid, RelId, Result, SpaceId, TxnId};
use pgarbor_storage::TreeSnapshot;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What a relation holds for the snapshots taken before the change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageChange {
    /// Nothing: TRUNCATE, or a rewrite whose rows are new row versions (ALTER TABLE).
    Emptied,
    /// The new rows, as PostgreSQL writes them frozen (REFRESH MATERIALIZED VIEW).
    Frozen,
    /// The entries a frozen refresh left, kept when the same transaction goes on to change them.
    Kept(Arc<BTreeMap<Vec<u8>, Vec<u8>>>),
}

type Changed = BTreeMap<RelId, Change>;

/// The key ranges `[low, high)` of a relation: its rows or entries, and where moved rows are.
pub(crate) fn relation_ranges(relid: RelId) -> [(Vec<u8>, Vec<u8>); 2] {
    let rel_end = match relid.checked_add(1) {
        Some(next) => next.to_be_bytes().to_vec(),
        None => [relid.to_be_bytes().as_slice(), &[0xff; 9], &[0]].concat(),
    };
    let mut pos_end = position_key(relid, u64::MAX);
    pos_end.push(0);
    [(relid.to_be_bytes().to_vec(), rel_end), (positions_key(relid), pos_end)]
}

/// The last storage change of a relation.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    at: CommitSeq,
    kind: StorageChange,
    /// The database and the shared tree as the commit left them, where a frozen relation's rows are read:
    /// later commits change them under ids an older snapshot does not see.
    tree: Option<(TreeSnapshot, Option<TreeSnapshot>)>,
}

impl PartialEq for Change {
    fn eq(&self, other: &Change) -> bool {
        (self.at, &self.kind) == (other.at, &other.kind)
    }
}

const READER_SHARDS: usize = 64;

#[repr(align(64))]
#[derive(Debug, Default)]
struct ReaderShard(Mutex<HashMap<TxnId, CommitSeq>>);

impl ReaderShard {
    fn lock(&self) -> MutexGuard<'_, HashMap<TxnId, CommitSeq>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Default)]
struct ChangesInner {
    /// Snapshots that outlive the statement that took them (exported or imported ones).
    kept: HashMap<TxnId, CommitSeq>,
    changes: HashMap<(BranchId, Oid, RelId), Change>,
}

/// Committed storage changes that a running transaction may have to know.
///
/// Lock order: always `changes` -> `readers[0..READER_SHARDS]`. Never lock `changes` while holding
/// a reader shard lock.
#[derive(Debug)]
pub(crate) struct StorageChanges {
    /// Transactions with a snapshot of their own, sharded by `TxnId` to eliminate global contention.
    readers: Box<[ReaderShard; READER_SHARDS]>,
    active_readers: AtomicUsize,
    active_kept: AtomicUsize,
    has_changes: AtomicBool,
    changes: Mutex<ChangesInner>,
}

impl Default for StorageChanges {
    fn default() -> StorageChanges {
        StorageChanges {
            readers: Box::new(std::array::from_fn(|_| ReaderShard::default())),
            active_readers: AtomicUsize::new(0),
            active_kept: AtomicUsize::new(0),
            has_changes: AtomicBool::new(false),
            changes: Mutex::default(),
        }
    }
}

impl StorageChanges {
    fn shard(&self, txn: TxnId) -> &ReaderShard {
        &self.readers[(txn.0 as usize) & (READER_SHARDS - 1)]
    }

    fn changes(&self) -> MutexGuard<'_, ChangesInner> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Before transaction `txn` takes its snapshot (`taken` = 0), and again once it has it.
    pub(crate) fn add_reader(&self, txn: TxnId, taken: CommitSeq) {
        let mut shard = self.shard(txn).lock();
        if shard.insert(txn, taken).is_none() {
            self.active_readers.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Transaction `txn` has to know the changes after `taken` until it ends.
    pub(crate) fn keep_since(&self, txn: TxnId, taken: CommitSeq) {
        let mut inner = self.changes();
        let entry = inner.kept.entry(txn);
        match entry {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(taken);
                self.active_kept.fetch_add(1, Ordering::SeqCst);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                *e.get_mut() = (*e.get()).min(taken);
            }
        }
    }

    pub(crate) fn remove_reader(&self, txn: TxnId) {
        let removed = {
            let mut shard = self.shard(txn).lock();
            let removed = shard.remove(&txn).is_some();
            if removed {
                self.active_readers.fetch_sub(1, Ordering::SeqCst);
            }
            removed
        };
        if self.active_kept.load(Ordering::SeqCst) == 0 && !self.has_changes.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.changes();
        let kept_removed = inner.kept.remove(&txn).is_some();
        if kept_removed {
            self.active_kept.fetch_sub(1, Ordering::SeqCst);
        }
        if (!removed && !kept_removed) || inner.changes.is_empty() {
            return;
        }
        let mut oldest = inner.kept.values().min().copied();
        if oldest != Some(CommitSeq(0)) {
            for shard in self.readers.iter() {
                let guard = shard.lock();
                if let Some(m) = guard.values().min().copied() {
                    oldest = Some(oldest.map_or(m, |cur| cur.min(m)));
                    if oldest == Some(CommitSeq(0)) {
                        break;
                    }
                }
            }
        }
        match oldest {
            None => inner.changes.clear(),
            Some(oldest) => inner.changes.retain(|_, change| change.at > oldest),
        }
        self.has_changes.store(!inner.changes.is_empty(), Ordering::SeqCst);
    }

    /// The commit `seq` made `changes`. Called before its table locks go, so whoever gets one sees them.
    /// `head` reads the trees the commit left; it is called only when a reader needs them.
    pub(crate) fn publish(
        &self,
        branch: BranchId,
        database: Oid,
        seq: CommitSeq,
        changes: &[(SubXactId, RelId, StorageChange)],
        head: impl FnOnce() -> Option<(TreeSnapshot, Option<TreeSnapshot>)>,
    ) {
        if changes.is_empty() {
            return;
        }
        if self.active_readers.load(Ordering::SeqCst) == 0 && self.active_kept.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut inner = self.changes();
        if self.active_readers.load(Ordering::SeqCst) == 0 && inner.kept.is_empty() {
            return;
        }
        let head = changes.iter().any(|c| c.2 == StorageChange::Frozen).then(head).flatten();
        for (_, relid, kind) in changes {
            let tree = head.clone().filter(|_| *kind == StorageChange::Frozen);
            inner.changes.insert((branch, database, *relid), Change { at: seq, kind: kind.clone(), tree });
        }
        self.has_changes.store(!inner.changes.is_empty(), Ordering::SeqCst);
    }

    pub(crate) fn since(&self, branch: BranchId, database: Oid, seq: CommitSeq) -> Changed {
        if !self.has_changes.load(Ordering::Acquire) {
            return Changed::new();
        }
        let inner = self.changes();
        let of_database = inner.changes.iter().filter(|((b, d, _), c)| *b == branch && *d == database && c.at > seq);
        of_database.map(|((_, _, relid), change)| (*relid, change.clone())).collect()
    }
}

#[derive(Clone, Debug)]
enum Source {
    Later,
    Nowhere,
    /// The trees as one commit left them.
    At(TreeSnapshot, Option<TreeSnapshot>),
    Kept(Arc<BTreeMap<Vec<u8>, Vec<u8>>>),
}

/// Committed data newer than a transaction's snapshot, and the keys that are read from it.
#[derive(Debug)]
pub struct LaterCatalog {
    tree: TreeSnapshot,
    shared: Option<TreeSnapshot>,
    commit_seq: CommitSeq,
    changed: Changed,
    /// What this transaction has emptied or rewritten itself, which no other has been told of yet.
    own: BTreeMap<RelId, StorageChange>,
    /// Disjoint key ranges `[low, high)` in key order that are not read from the snapshot.
    ranges: Vec<(Vec<u8>, Vec<u8>, Source)>,
}

impl LaterCatalog {
    pub(crate) fn new(tree: TreeSnapshot, shared: Option<TreeSnapshot>, commit_seq: CommitSeq, changed: Changed, own: BTreeMap<RelId, StorageChange>) -> LaterCatalog {
        // Sequences are not versioned: their state is always the latest.
        let latest = (SpaceId::CATALOG.prefix().to_vec(), SpaceId(SpaceId::SEQUENCES.0 + 1).prefix().to_vec());
        // The versions of the catalog, `cat:version` and so on, are beside it.
        let version = |end: &[u8]| [&SpaceId::BRANCH_META.prefix()[..], end].concat();
        let mut ranges = vec![(latest.0, latest.1, Source::Later), (version(b"cat:"), version(b"cat;"), Source::Later)];
        let committed = changed.iter().filter(|(relid, _)| !own.contains_key(relid)).map(|(relid, change)| {
            let source = match (&change.kind, &change.tree) {
                (StorageChange::Emptied, _) => Source::Nowhere,
                (StorageChange::Frozen, Some((tree, shared))) => Source::At(tree.clone(), shared.clone()),
                (StorageChange::Frozen, None) => Source::Later,
                (StorageChange::Kept(entries), _) => Source::Kept(Arc::clone(entries)),
            };
            (relid, source)
        });
        let mine = own.iter().map(|(relid, kind)| {
            let source = match kind {
                StorageChange::Emptied => Source::Nowhere,
                StorageChange::Frozen | StorageChange::Kept(_) => Source::Later,
            };
            (relid, source)
        });
        for (relid, source) in committed.chain(mine) {
            // The rows or entries, and where moved rows are.
            for (first, end) in relation_ranges(*relid) {
                ranges.push((first, end, source.clone()));
            }
        }
        ranges.sort_by(|a, b| a.0.cmp(&b.0));
        LaterCatalog { tree, shared, commit_seq, changed, own, ranges }
    }

    pub(crate) fn commit_seq(&self) -> CommitSeq {
        self.commit_seq
    }

    pub(crate) fn own(&self) -> &BTreeMap<RelId, StorageChange> {
        &self.own
    }

    pub(crate) fn changed(&self) -> &Changed {
        &self.changed
    }

    /// The value of `key` if it is not read from the snapshot.
    pub(crate) fn get(&self, key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        let after = self.ranges.partition_point(|(low, _, _)| low.as_slice() <= key);
        match after.checked_sub(1).and_then(|i| self.ranges.get(i)).filter(|(_, high, _)| key < high.as_slice()) {
            None => Ok(None),
            Some((_, _, Source::Nowhere)) => Ok(Some(None)),
            Some((_, _, Source::Later)) => crate::txn::base_get(&self.tree, self.shared.as_ref(), key).map(Some),
            Some((_, _, Source::At(tree, shared))) => crate::txn::base_get(tree, shared.as_ref(), key).map(Some),
            Some((_, _, Source::Kept(entries))) => Ok(Some(entries.get(key).cloned())),
        }
    }

    /// Scan `own`, except for the ranges that are read elsewhere.
    pub(crate) fn scan<'a>(
        &'a self,
        own: (&'a TreeSnapshot, Option<&'a TreeSnapshot>),
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<KvIter<'a>> {
        let mut out: Vec<KvIter<'a>> = Vec::new();
        let mut from: &[u8] = &[];
        for (low, high, source) in &self.ranges {
            if let Some((lower, upper)) = shared_keys::clip(lower, upper, from, low) {
                out.push(crate::txn::base_scan(own.0, own.1, lower, upper)?);
            }
            let there = match source {
                Source::Later => Some((&self.tree, self.shared.as_ref())),
                Source::Nowhere => None,
                Source::Kept(entries) => {
                    if let Some((lower, upper)) = shared_keys::clip(lower, upper, low, high)
                        && !matches!((lower, upper), (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) if a >= b && !(a == b && matches!((lower, upper), (Bound::Included(_), Bound::Included(_)))))
                    {
                        let found = entries.range::<[u8], _>((lower, upper));
                        out.push(Box::new(found.map(|(key, value)| Ok((key.clone(), value.clone())))));
                    }
                    None
                }
                Source::At(tree, shared) => Some((tree, shared.as_ref())),
            };
            if let Some((lower, upper)) = shared_keys::clip(lower, upper, low, high)
                && let Some((tree, shared)) = there
            {
                out.push(crate::txn::base_scan(tree, shared, lower, upper)?);
            }
            from = high;
        }
        let past = match upper {
            Bound::Included(k) => k >= from,
            Bound::Excluded(k) => k > from,
            Bound::Unbounded => true,
        };
        if past {
            let lower = match lower {
                Bound::Included(k) | Bound::Excluded(k) if k >= from => lower,
                _ => Bound::Included(from),
            };
            out.push(crate::txn::base_scan(own.0, own.1, lower, upper)?);
        }
        Ok(match out.len() {
            1 => out.swap_remove(0),
            _ => Box::new(out.into_iter().flatten()),
        })
    }

    /// Descending scan of `own`, except for the ranges that are read elsewhere.
    pub(crate) fn scan_rev<'a>(
        &'a self,
        own: (&'a TreeSnapshot, Option<&'a TreeSnapshot>),
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<KvIter<'a>> {
        type BoundPair<'k> = (Bound<&'k [u8]>, Bound<&'k [u8]>);
        fn clip_tail<'k>(
            lower: Bound<&'k [u8]>,
            upper: Bound<&'k [u8]>,
            low: &'k [u8],
            high: Option<&'k [u8]>,
        ) -> Option<BoundPair<'k>> {
            match high {
                Some(high) => shared_keys::clip(lower, upper, low, high),
                None => {
                    let past = match upper {
                        Bound::Included(k) => k >= low,
                        Bound::Excluded(k) => k > low,
                        Bound::Unbounded => true,
                    };
                    past.then(|| {
                        let lo = match lower {
                            Bound::Included(k) | Bound::Excluded(k) if k >= low => lower,
                            _ => Bound::Included(low),
                        };
                        (lo, upper)
                    })
                }
            }
        }

        let mut out: Vec<KvIter<'a>> = Vec::new();
        let mut to: Option<&[u8]> = None;
        for (low, high, source) in self.ranges.iter().rev() {
            if let Some((lo, hi)) = clip_tail(lower, upper, high, to) {
                out.push(crate::txn::base_scan_rev(own.0, own.1, lo, hi)?);
            }
            if let Some((lo, hi)) = shared_keys::clip(lower, upper, low, high) {
                match source {
                    Source::Later => out.push(crate::txn::base_scan_rev(&self.tree, self.shared.as_ref(), lo, hi)?),
                    Source::Nowhere => {}
                    Source::Kept(entries) => {
                        let found = entries.range::<[u8], _>((lo, hi)).rev();
                        out.push(Box::new(found.map(|(key, value)| Ok((key.clone(), value.clone())))));
                    }
                    Source::At(tree, shared) => out.push(crate::txn::base_scan_rev(tree, shared.as_ref(), lo, hi)?),
                }
            }
            to = Some(low);
        }
        if let Some((lo, hi)) = clip_tail(lower, upper, &[], to) {
            out.push(crate::txn::base_scan_rev(own.0, own.1, lo, hi)?);
        }
        Ok(match out.len() {
            1 => out.swap_remove(0),
            _ => Box::new(out.into_iter().flatten()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn relation_ranges_bounds_adjacent_prefix_keys() {
        let [(lo, hi), _] = relation_ranges(16384);
        let long_key = [16384u32.to_be_bytes().as_slice(), &[0xff; 9], &[0x01, 0x00]].concat();
        assert!(lo <= long_key && long_key < hi);
        let next_4 = 16385u32.to_be_bytes().to_vec();
        let next_5 = [16385u32.to_be_bytes().as_slice(), &[0x00]].concat();
        assert!(next_4 >= hi);
        assert!(next_5 >= hi);
    }

    #[test]
    fn sharded_storage_changes_tracks_readers_kept_and_pruning() {
        let sc = StorageChanges::default();
        let b = BranchId([1; 16]);
        let db = 5;
        let rel = 16384;
        let ch = [(SubXactId(0), rel, StorageChange::Emptied)];

        // No readers: publish records nothing and fast path stays clean.
        sc.publish(b, db, CommitSeq(10), &ch, || None);
        assert!(sc.since(b, db, CommitSeq(0)).is_empty());
        assert!(!sc.has_changes.load(Ordering::Acquire));

        // Reader added before commit observes the change; removed reader prunes it.
        sc.add_reader(TxnId(1), CommitSeq(0));
        sc.publish(b, db, CommitSeq(11), &ch, || None);
        sc.add_reader(TxnId(1), CommitSeq(5));
        assert!(sc.since(b, db, CommitSeq(5)).contains_key(&rel));
        assert!(sc.since(b, db, CommitSeq(11)).is_empty());

        sc.add_reader(TxnId(2), CommitSeq(12));
        sc.remove_reader(TxnId(1));
        // Oldest remaining reader is at 12, so change at 11 is pruned.
        assert!(sc.since(b, db, CommitSeq(0)).is_empty());
        assert!(!sc.has_changes.load(Ordering::Acquire));
        sc.remove_reader(TxnId(2));
        assert_eq!(sc.active_readers.load(Ordering::Acquire), 0);

        // Kept snapshot retains changes even without a readers entry.
        sc.keep_since(TxnId(3), CommitSeq(20));
        sc.keep_since(TxnId(3), CommitSeq(15));
        assert_eq!(sc.active_kept.load(Ordering::Acquire), 1);
        sc.publish(b, db, CommitSeq(18), &ch, || None);
        assert!(sc.since(b, db, CommitSeq(15)).contains_key(&rel));
        sc.remove_reader(TxnId(3));
        assert_eq!(sc.active_kept.load(Ordering::Acquire), 0);
        assert!(!sc.has_changes.load(Ordering::Acquire));
    }

    #[test]
    fn concurrent_add_remove_readers_leaves_clean_state() {
        let sc = Arc::new(StorageChanges::default());
        let b = BranchId([2; 16]);
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let sc = Arc::clone(&sc);
                thread::spawn(move || {
                    for i in 0..500u64 {
                        let txn = TxnId(t * 10_000 + i + 1);
                        sc.add_reader(txn, CommitSeq(0));
                        sc.add_reader(txn, CommitSeq(i + 1));
                        if i % 50 == 0 {
                            sc.publish(
                                b,
                                5,
                                CommitSeq(i + 2),
                                &[(SubXactId(0), 100 + t as u32, StorageChange::Emptied)],
                                || None,
                            );
                        }
                        let _ = sc.since(b, 5, CommitSeq(i));
                        sc.remove_reader(txn);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join thread");
        }
        assert_eq!(sc.active_readers.load(Ordering::Acquire), 0);
        assert_eq!(sc.active_kept.load(Ordering::Acquire), 0);
        assert!(!sc.has_changes.load(Ordering::Acquire));
    }
}
