//! Who deleted, replaced or locked a stored row version (amendment `pgarbor-common-row-versions`).
//!
//! PostgreSQL writes this into the version itself (`t_xmax`, `t_cid`). Here a transaction's writes stay
//! private until it commits, so the engine keeps the marks in memory: other sessions see them while the
//! writer runs, and after it rolled back, as in PostgreSQL. A committed deletion takes its version with it;
//! the mark goes once no older transaction can still see that version.
//!
//! Marks are keyed by the version's slot, which no other version of the table shares, and neighbours
//! with equal marks form one run: a bulk DELETE of a table is one entry.
use crate::locks::mode::LockMode;
use crate::txn::strength;
use pgarbor_common::{BranchId, Oid, RelId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// Runs kept for finished transactions. Past it they are dropped, which reads as PostgreSQL's VACUUM
/// having frozen the rows: `xmax` 0.
const MAX_SETTLED_RUNS: usize = 1 << 16;

/// The storage a slot number belongs to: a rewritten or truncated table numbers its slots again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StorageKey {
    pub branch: BranchId,
    pub database: Oid,
    pub relid: RelId,
    pub storage: u64,
}

/// `xmax` of a version and, when a command ended the version, that command.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowMark {
    pub xmax: u64,
    pub cid: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    last: u64,
    mark: RowMark,
    /// Row lock of `mark.xmax`. None: the version was deleted or replaced, or `xmax` names a group.
    lock: Option<LockMode>,
}

#[derive(Debug, Default)]
struct Inner {
    rows: HashMap<StorageKey, BTreeMap<u64, Run>>,
    runs: usize,
    /// Transactions with marks that have not finished.
    running: HashSet<u64>,
    /// Groups of transactions that lock one row together (PG MultiXact), by group id.
    groups: HashMap<u64, Vec<(u64, LockMode)>>,
    next_group: u64,
    /// Ended versions of committed transactions: (first transaction id that cannot see them, where).
    dead: VecDeque<(u64, Vec<EndedRun>)>,
}

/// Slots of versions one transaction ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EndedRun {
    pub xid: u64,
    pub key: StorageKey,
    pub first: u64,
    pub last: u64,
}

// CONTRACT
#[derive(Debug, Default)]
pub struct RowMarks {
    inner: Mutex<Inner>,
}

impl Inner {
    fn get(&self, key: &StorageKey, slot: u64) -> Option<Run> {
        let (_, run) = self.rows.get(key)?.range(..=slot).next_back()?;
        (run.last >= slot).then_some(*run)
    }

    fn set(&mut self, key: StorageKey, slot: u64, mark: RowMark, lock: Option<LockMode>) {
        self.clear(&key, slot, slot);
        let rows = self.rows.entry(key).or_default();
        let (mut first, mut run) = (slot, Run { last: slot, mark, lock });
        let same = |other: &Run| other.mark == mark && other.lock == lock;
        let before = rows.range(..slot).next_back().map(|(k, r)| (*k, *r));
        if let Some((start, _)) = before.filter(|(_, r)| r.last + 1 == slot && same(r)) {
            rows.remove(&start);
            self.runs -= 1;
            first = start;
        }
        if let Some(next) = slot.checked_add(1).and_then(|s| rows.get(&s).copied().map(|r| (s, r))).filter(|(_, r)| same(r)) {
            rows.remove(&next.0);
            self.runs -= 1;
            run.last = next.1.last;
        }
        rows.insert(first, run);
        self.runs += 1;
    }

    /// Drop the marks of the slots `first..=last`.
    fn clear(&mut self, key: &StorageKey, first: u64, last: u64) {
        let Some(rows) = self.rows.get_mut(key) else { return };
        let start = rows.range(..=first).next_back().filter(|(_, r)| r.last >= first).map_or(first, |(k, _)| *k);
        let hit: Vec<(u64, Run)> = rows.range(start..=last).map(|(k, r)| (*k, *r)).collect();
        for (from, run) in hit {
            rows.remove(&from);
            self.runs -= 1;
            if from < first {
                rows.insert(from, Run { last: first - 1, ..run });
                self.runs += 1;
            }
            if run.last > last {
                rows.insert(last + 1, run);
                self.runs += 1;
            }
        }
        if rows.is_empty() {
            self.rows.remove(key);
        }
    }

    /// Row locks other transactions still hold on the version, from its mark.
    fn holders(&self, run: Option<Run>) -> Vec<(u64, LockMode)> {
        let Some(run) = run else { return Vec::new() };
        let mut held = match (run.lock, self.groups.get(&run.mark.xmax)) {
            (Some(mode), _) => vec![(run.mark.xmax, mode)],
            (None, Some(group)) if run.mark.cid.is_none() => group.clone(),
            _ => Vec::new(),
        };
        held.retain(|(xid, _)| self.running.contains(xid));
        held
    }

    fn group(&mut self, members: Vec<(u64, LockMode)>) -> u64 {
        if let Some((id, _)) = self.groups.iter().find(|(_, m)| **m == members) {
            return *id;
        }
        self.next_group += 1;
        self.groups.insert(self.next_group, members);
        self.next_group
    }

    /// Forget the marks nobody running made, once there are too many.
    fn limit(&mut self) {
        if self.runs <= MAX_SETTLED_RUNS {
            return;
        }
        let (running, groups) = (&self.running, &self.groups);
        let live = |r: &Run| {
            running.contains(&r.mark.xmax)
                || (r.lock.is_none() && groups.get(&r.mark.xmax).is_some_and(|g| g.iter().any(|(x, _)| running.contains(x))))
        };
        for rows in self.rows.values_mut() {
            rows.retain(|_, r| live(r));
        }
        self.rows.retain(|_, rows| !rows.is_empty());
        self.runs = self.rows.values().map(BTreeMap::len).sum();
        let used: HashSet<u64> = self.rows.values().flat_map(|rows| rows.values().map(|r| r.mark.xmax)).collect();
        self.groups.retain(|id, _| used.contains(id));
    }
}

impl RowMarks {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The mark of the version at `slot`, if any transaction left one.
    pub fn get(&self, key: &StorageKey, slot: u64) -> Option<RowMark> {
        self.lock().get(key, slot).map(|r| r.mark)
    }

    /// `xid` (one of `own`) locked the version (PG `heap_lock_tuple`): it becomes the version's
    /// `xmax`, together with the other lockers still running. `stored` is the `xmax` the version was
    /// written with.
    pub(crate) fn lock_version(&self, key: StorageKey, slot: u64, stored: u64, xid: u64, own: &dyn Fn(u64) -> bool, mode: LockMode) {
        let mut inner = self.lock();
        let run = inner.get(&key, slot);
        if run.is_none() && own(stored) {
            return;
        }
        let mut held = inner.holders(run);
        // A lock at least this strong is already ours.
        if held.iter().any(|(x, m)| own(*x) && strength(*m) >= strength(mode)) {
            return;
        }
        held.retain(|(x, _)| *x != xid);
        inner.running.insert(xid);
        if held.is_empty() {
            return inner.set(key, slot, RowMark { xmax: xid, cid: None }, Some(mode));
        }
        held.push((xid, mode));
        held.sort_unstable_by_key(|(x, _)| *x);
        let group = inner.group(held);
        inner.set(key, slot, RowMark { xmax: group, cid: None }, None);
    }

    /// Command `cid` of `xid` deleted or replaced the version. Returns the `xmax` its replacement
    /// starts with: that of the lockers still running, `xid`'s own transaction included. `stored` as in
    /// [`RowMarks::lock_version`].
    pub(crate) fn end_version(&self, key: StorageKey, slot: u64, stored: u64, xid: u64, cid: u32) -> u64 {
        let mut inner = self.lock();
        let run = inner.get(&key, slot);
        let mut held = inner.holders(run);
        let inherited = match run {
            Some(run) if !held.is_empty() => run.mark.xmax,
            None if inner.running.contains(&stored) => stored,
            _ => 0,
        };
        inner.running.insert(xid);
        held.retain(|(x, _)| *x != xid);
        let xmax = if held.is_empty() {
            xid
        } else {
            held.push((xid, LockMode::ForNoKeyUpdate));
            held.sort_unstable_by_key(|(x, _)| *x);
            inner.group(held)
        };
        inner.set(key, slot, RowMark { xmax, cid: Some(cid) }, None);
        inherited
    }

    /// `xids` rolled back or committed. `ended` are the versions a commit made unreachable for
    /// transactions from `horizon` on.
    pub(crate) fn finish(&self, xids: &[u64], horizon: u64, ended: Vec<EndedRun>) {
        let mut inner = self.lock();
        for xid in xids {
            inner.running.remove(xid);
        }
        if !ended.is_empty() {
            inner.dead.push_back((horizon, ended));
        }
        inner.limit();
    }

    /// Drop the marks of versions no transaction can see: `oldest` is the oldest one running.
    pub(crate) fn prune(&self, oldest: impl FnOnce() -> u64) {
        let mut inner = self.lock();
        if inner.dead.is_empty() {
            return;
        }
        let oldest = oldest();
        while let Some((_, ended)) = inner.dead.pop_front_if(|(horizon, _)| *horizon <= oldest) {
            for run in ended {
                inner.clear(&run.key, run.first, run.last);
            }
        }
    }

    /// The slots `first..=last` hold no version any more.
    pub(crate) fn forget_slots(&self, key: &StorageKey, first: u64, last: u64) {
        self.lock().clear(key, first, last);
    }

    /// The storage no longer exists.
    pub(crate) fn forget_storage(&self, key: &StorageKey) {
        let mut inner = self.lock();
        if let Some(rows) = inner.rows.remove(key) {
            inner.runs -= rows.len();
        }
    }

    pub(crate) fn forget_branch(&self, branch: &BranchId) {
        let mut inner = self.lock();
        inner.rows.retain(|k, _| k.branch != *branch);
        inner.runs = inner.rows.values().map(BTreeMap::len).sum();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: StorageKey = StorageKey { branch: BranchId([1; 16]), database: 5, relid: 16400, storage: 0 };

    fn mark(xmax: u64, cid: Option<u32>) -> Option<RowMark> {
        Some(RowMark { xmax, cid })
    }

    #[test]
    fn a_bulk_delete_is_one_run_and_can_be_split() {
        let marks = RowMarks::default();
        for slot in [1, 2, 3, 5, 4] {
            assert_eq!(marks.end_version(KEY, slot, 0, 10, 0), 0);
        }
        assert_eq!(marks.lock().runs, 1);
        marks.finish(&[10], 11, Vec::new());
        // Rolled back, yet visible until another transaction overwrites it.
        assert_eq!(marks.get(&KEY, 3), mark(10, Some(0)));
        marks.lock_version(KEY, 3, 0, 12, &|x| x == 12, LockMode::ForUpdate);
        assert_eq!(marks.lock().runs, 3);
        assert_eq!([2, 3, 4, 6].map(|s| marks.get(&KEY, s).map(|m| m.xmax)), [Some(10), Some(12), Some(10), None]);
    }

    #[test]
    fn a_replacement_inherits_the_locks_still_held() {
        let marks = RowMarks::default();
        marks.lock_version(KEY, 1, 0, 10, &|x| x == 10, LockMode::ForUpdate);
        assert_eq!(marks.end_version(KEY, 1, 0, 10, 4), 10);
        assert_eq!(marks.get(&KEY, 1), mark(10, Some(4)));
        // A finished locker leaves nothing to inherit.
        marks.lock_version(KEY, 2, 0, 10, &|x| x == 10, LockMode::ForUpdate);
        marks.finish(&[10], 11, Vec::new());
        assert_eq!(marks.end_version(KEY, 2, 0, 11, 0), 0);
    }

    #[test]
    fn shared_lockers_form_a_group() {
        let marks = RowMarks::default();
        marks.lock_version(KEY, 1, 0, 10, &|x| x == 10, LockMode::ForShare);
        marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForShare);
        let group = marks.get(&KEY, 1);
        assert_eq!(group, mark(1, None));
        // Asking again for a lock already held changes nothing.
        marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForKeyShare);
        assert_eq!(marks.get(&KEY, 1), group);
        marks.finish(&[10, 11], 12, Vec::new());
        marks.lock_version(KEY, 1, 0, 12, &|x| x == 12, LockMode::ForShare);
        assert_eq!(marks.get(&KEY, 1), mark(12, None));
    }

    #[test]
    fn committed_deletions_go_when_no_older_transaction_runs() {
        let marks = RowMarks::default();
        marks.end_version(KEY, 7, 0, 10, 0);
        marks.finish(&[10], 12, vec![EndedRun { xid: 10, key: KEY, first: 7, last: 7 }]);
        marks.prune(|| 11);
        assert_eq!(marks.get(&KEY, 7), mark(10, Some(0)));
        marks.prune(|| 12);
        assert_eq!(marks.get(&KEY, 7), None);
        assert_eq!(marks.lock().runs, 0);
    }
}
