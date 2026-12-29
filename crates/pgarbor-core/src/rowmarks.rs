//! Who deleted, replaced or locked a stored row version (amendment `pgarbor-common-row-versions`).
//!
//! PostgreSQL writes this into the version itself (`t_xmax`, `t_cid`). Here a transaction's writes stay
//! private until it commits, so the engine keeps the marks in memory: other sessions see them while the
//! writer runs, and after it rolled back, as in PostgreSQL. A committed deletion takes its version with it;
//! the mark goes once no older transaction can still see that version.
//!
//! Marks are keyed by the version's slot, which no other version of the table shares, and neighbours
//! with equal marks form one run: a bulk DELETE of a table is one entry.
//!
//! Sharded into 64 cache-line-aligned row shards by `(StorageKey, slot >> BUCKET_SHIFT)` and 64
//! cache-line-aligned running-xid shards by `xid & 63`, with lock-free empty checks for `moved` and
//! `rekeys`. Lock order: `row_shard[s] -> running_shard[r]` (never hold two shards of either kind;
//! `moved` and `rekeys` are leaf locks).
use crate::locks::mode::LockMode;
use crate::txn::strength;
use pgarbor_common::{BranchId, CommitSeq, Oid, RelId};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

#[path = "rowmarks_shard.rs"]
mod shard;
use shard::{
    hash_key_bucket, shard_of_slot, split_run_by_bucket, Holder, RowShard, RunningSet,
    BUCKET_SHIFT, MAX_SETTLED_RUNS, SHARDS,
};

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

/// How a version was replaced, as far as its mark tells ([`RowMarks::replaced`]).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Replaced {
    /// The replacement has the same key, so FOR KEY SHARE does not conflict with it (PG: no
    /// `HEAP_KEYS_UPDATED` on the version).
    pub key_kept: bool,
    /// The transaction that replaced it has not finished.
    pub running: bool,
}

#[derive(Debug, Default)]
struct MovedState {
    /// Row ids that committed transactions moved to another partition, as first => last.
    moved: HashMap<StorageKey, BTreeMap<u64, u64>>,
    /// The runs of `moved`: (first transaction id that cannot see the rows in their old place, where).
    moves: VecDeque<(u64, Vec<EndedRun>)>,
}

/// What one transaction replaced under FOR UPDATE.
#[derive(Debug)]
struct Rekeyed {
    /// The first transaction id that cannot see the older versions.
    horizon: u64,
    seq: CommitSeq,
    rows: Vec<EndedRun>,
}

/// Slots of versions one transaction ended, or ids of rows it moved to another partition or gave another key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EndedRun {
    pub xid: u64,
    pub key: StorageKey,
    pub first: u64,
    pub last: u64,
}

/// One transaction's mark on a run of slots; `ended` is the command that deleted or replaced them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Marked {
    pub key: StorageKey,
    pub first: u64,
    pub last: u64,
    pub xid: u64,
    pub mode: LockMode,
    pub ended: Option<u32>,
}

// CONTRACT
#[derive(Debug)]
pub struct RowMarks {
    shards: Box<[RowShard]>,
    running: RunningSet,
    next_group: AtomicU64,
    total_runs: AtomicUsize,
    dead_mask: AtomicU64,
    has_moved: AtomicBool,
    moved: Mutex<MovedState>,
    has_rekeys: AtomicBool,
    rekeys: Mutex<VecDeque<Rekeyed>>,
}

impl Default for RowMarks {
    fn default() -> Self {
        let shards: Vec<RowShard> = (0..SHARDS).map(|_| RowShard::default()).collect();
        RowMarks {
            shards: shards.into_boxed_slice(),
            running: RunningSet::default(),
            next_group: AtomicU64::new(0),
            total_runs: AtomicUsize::new(0),
            dead_mask: AtomicU64::new(0),
            has_moved: AtomicBool::new(false),
            moved: Mutex::new(MovedState::default()),
            has_rekeys: AtomicBool::new(false),
            rekeys: Mutex::new(VecDeque::new()),
        }
    }
}

impl RowMarks {
    #[inline]
    fn shard(&self, idx: usize) -> &RowShard {
        &self.shards[idx]
    }

    /// The mark of the version at `slot`, if any transaction left one.
    pub fn get(&self, key: &StorageKey, slot: u64) -> Option<RowMark> {
        let shard = self.shard(shard_of_slot(key, slot));
        if !shard.has_rows.load(Ordering::Acquire) {
            return None;
        }
        shard
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key, slot)
            .map(|r| RowMark { cid: r.mark.cid.or(r.left), ..r.mark })
    }

    /// Whether a running transaction other than `own` deleted or replaced the version at `slot`.
    pub(crate) fn being_ended(&self, key: &StorageKey, slot: u64, own: &dyn Fn(u64) -> bool) -> bool {
        let shard = self.shard(shard_of_slot(key, slot));
        if !shard.has_rows.load(Ordering::Acquire) {
            return false;
        }
        let inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(run) = inner.get(key, slot).filter(|run| run.mark.cid.is_some()) else { return false };
        match run.holder {
            Holder::Lock(_) => false,
            Holder::Ended(_) => !own(run.mark.xmax) && self.running.contains(run.mark.xmax),
            // The command is that of the member with the strength of an update.
            Holder::Group => inner.groups.get(&run.mark.xmax).is_some_and(|group| {
                let writes = strength(LockMode::ForNoKeyUpdate);
                group
                    .members
                    .iter()
                    .any(|(x, mode)| strength(*mode) >= writes && !own(*x) && self.running.contains(*x))
            }),
        }
    }

    /// `xid` (one of `own`) locked the version (PG `heap_lock_tuple`): it becomes the version's
    /// `xmax`, together with the other lockers still running. `stored` is the `xmax` the version was
    /// written with.
    pub(crate) fn lock_version(
        &self,
        key: StorageKey,
        slot: u64,
        stored: u64,
        xid: u64,
        own: &dyn Fn(u64) -> bool,
        mode: LockMode,
    ) {
        let shard = self.shard(shard_of_slot(&key, slot));
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let run = inner.get(&key, slot);
        // PG gives a replacement only the KEY SHARE part of the locks on the version before it.
        if run.is_none() && own(stored) && mode == LockMode::ForKeyShare {
            return;
        }
        let mut held = inner.holders(run, &self.running);
        // A lock at least this strong is already ours.
        if held.iter().any(|(x, m)| own(*x) && strength(*m) >= strength(mode)) {
            return;
        }
        held.retain(|(x, _)| *x != xid);
        self.running.insert(xid);
        if held.is_empty() {
            return inner.set(
                key,
                slot,
                RowMark { xmax: xid, cid: None },
                Holder::Lock(mode),
                &self.total_runs,
                &shard.has_rows,
            );
        }
        // Only FOR KEY SHARE gets here while another transaction replaces the version: it stays replaced.
        let writer = held.iter().any(|(_, m)| strength(*m) >= strength(LockMode::ForNoKeyUpdate));
        let cid = run.and_then(|r| r.mark.cid).filter(|_| writer);
        held.push((xid, mode));
        held.sort_unstable_by_key(|(x, _)| *x);
        let group = inner.group(held, &self.next_group);
        inner.set(
            key,
            slot,
            RowMark { xmax: group, cid },
            Holder::Group,
            &self.total_runs,
            &shard.has_rows,
        );
    }

    /// How the version at `slot` was replaced, `None` if no mark says that it was. The one who replaced it
    /// may have rolled back.
    pub(crate) fn replaced(&self, key: &StorageKey, slot: u64) -> Option<Replaced> {
        let shard = self.shard(shard_of_slot(key, slot));
        if !shard.has_rows.load(Ordering::Acquire) {
            return None;
        }
        let inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let run = inner.get(key, slot).filter(|r| r.mark.cid.is_some())?;
        let writers = match run.holder {
            Holder::Lock(_) => return None,
            Holder::Ended(mode) => vec![(run.mark.xmax, mode)],
            Holder::Group => {
                let mut members = inner.groups.get(&run.mark.xmax)?.members.clone();
                members.retain(|(_, m)| strength(*m) >= strength(LockMode::ForNoKeyUpdate));
                members
            }
        };
        Some(Replaced {
            key_kept: writers.iter().all(|(_, m)| *m != LockMode::ForUpdate),
            running: writers.iter().any(|(x, _)| self.running.contains(*x)),
        })
    }

    /// Command `cid` of `xid` deleted or replaced the version; `mode` is the row lock that takes,
    /// `ForNoKeyUpdate` if the replacement has the same key. Returns the `xmax` its replacement
    /// starts with: that of the lockers still running, `xid`'s own transaction included. `stored` as in
    /// [`RowMarks::lock_version`].
    pub(crate) fn end_version(
        &self,
        key: StorageKey,
        slot: u64,
        stored: u64,
        xid: u64,
        cid: u32,
        mode: LockMode,
    ) -> u64 {
        let shard = self.shard(shard_of_slot(&key, slot));
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let run = inner.get(&key, slot);
        let mut held = inner.holders(run, &self.running);
        let inherited = match run {
            Some(run) if !held.is_empty() => run.mark.xmax,
            None if self.running.contains(stored) => stored,
            _ => 0,
        };
        self.running.insert(xid);
        // Nobody else can hold FOR UPDATE here. PG keeps the stronger of the own lock and the update's.
        let mode = if held.iter().any(|(_, m)| *m == LockMode::ForUpdate) {
            LockMode::ForUpdate
        } else {
            mode
        };
        held.retain(|(x, _)| *x != xid);
        let (xmax, holder) = if held.is_empty() {
            (xid, Holder::Ended(mode))
        } else {
            held.push((xid, mode));
            held.sort_unstable_by_key(|(x, _)| *x);
            (inner.group(held, &self.next_group), Holder::Group)
        };
        inner.set(
            key,
            slot,
            RowMark { xmax, cid: Some(cid) },
            holder,
            &self.total_runs,
            &shard.has_rows,
        );
        inherited
    }

    /// The marks the running transactions `own` made, so that they can be made again after a restart.
    pub(crate) fn marks_of(&self, own: &dyn Fn(u64) -> bool) -> Vec<Marked> {
        let mut out = Vec::new();
        for shard in self.shards.iter() {
            if !shard.has_rows.load(Ordering::Acquire) {
                continue;
            }
            let inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            for (key, runs) in &inner.rows {
                for (&first, run) in runs {
                    for (xid, mode) in inner.holders(Some(*run), &self.running) {
                        if own(xid) {
                            let ended =
                                run.mark.cid.filter(|_| strength(mode) >= strength(LockMode::ForNoKeyUpdate));
                            out.push(Marked { key: *key, first, last: run.last, xid, mode, ended });
                        }
                    }
                }
            }
        }
        // Locks come before the commands that end a version.
        out.sort_by_key(|m| (m.key, m.first, m.ended.is_some(), m.xid));
        out
    }

    fn push_dead(&self, s: usize, horizon: u64, runs: Vec<EndedRun>, need_limit: bool) {
        let shard = self.shard(s);
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.dead.push_back((horizon, runs));
        self.dead_mask.fetch_or(1u64 << s, Ordering::Release);
        if need_limit {
            inner.limit(&self.running, &self.total_runs, &shard.has_rows);
        }
    }

    /// `xids` rolled back or committed. `ended` are the versions a commit made unreachable for
    /// transactions from `horizon` on.
    pub(crate) fn finish(&self, xids: &[u64], horizon: u64, ended: Vec<EndedRun>) {
        // Push dead runs BEFORE removing `xids` from `running` so a concurrent `prune` cannot
        // observe the transaction finished without its dead marks queued.
        let need_limit = self.total_runs.load(Ordering::Relaxed) > MAX_SETTLED_RUNS;
        if ended.len() == 1 && (ended[0].first >> BUCKET_SHIFT) == (ended[0].last >> BUCKET_SHIFT) {
            let run = ended[0];
            self.push_dead(shard_of_slot(&run.key, run.first), horizon, vec![run], need_limit);
        } else if !ended.is_empty() {
            let mut by_shard: BTreeMap<usize, Vec<EndedRun>> = BTreeMap::new();
            for run in ended {
                split_run_by_bucket(run, |s, piece| {
                    by_shard.entry(s).or_default().push(piece);
                });
            }
            for (s, runs) in by_shard {
                self.push_dead(s, horizon, runs, need_limit);
            }
        }
        for &xid in xids {
            self.running.remove(xid);
        }
        if need_limit && let Some(&first_xid) = xids.first() {
            let s = (first_xid as usize) & (SHARDS - 1);
            let shard = self.shard(s);
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.limit(&self.running, &self.total_runs, &shard.has_rows);
        }
    }

    /// A committed transaction moved the rows `runs` to other partitions. Transactions before `horizon` may
    /// still find them in their old place.
    pub(crate) fn rows_moved(&self, horizon: u64, runs: Vec<EndedRun>) {
        if runs.is_empty() {
            return;
        }
        let mut state = self.moved.lock().unwrap_or_else(|e| e.into_inner());
        for run in &runs {
            state.moved.entry(run.key).or_default().insert(run.first, run.last);
        }
        state.moves.push_back((horizon, runs));
        self.has_moved.store(true, Ordering::Release);
    }

    /// Whether the deleted row `rowid` went to another partition (PG `HeapTupleHeaderIndicatesMovedPartitions`).
    pub(crate) fn moved_away(&self, key: &StorageKey, rowid: u64) -> bool {
        if !self.has_moved.load(Ordering::Acquire) {
            return false;
        }
        let state = self.moved.lock().unwrap_or_else(|e| e.into_inner());
        let run = state.moved.get(key).and_then(|runs| runs.range(..=rowid).next_back());
        run.is_some_and(|(_, last)| *last >= rowid)
    }

    /// The transaction that committed as `seq` replaced the rows `rows` under FOR UPDATE. Transactions before
    /// `horizon` may still read their older versions.
    pub(crate) fn rows_rekeyed(&self, horizon: u64, seq: CommitSeq, rows: Vec<EndedRun>) {
        if rows.is_empty() {
            return;
        }
        let mut rekeys = self.rekeys.lock().unwrap_or_else(|e| e.into_inner());
        rekeys.push_back(Rekeyed { horizon, seq, rows });
        self.has_rekeys.store(true, Ordering::Release);
    }

    /// Whether a commit after `seen` replaced row `rowid` under FOR UPDATE.
    pub(crate) fn rekeyed_after(&self, key: &StorageKey, rowid: u64, seen: CommitSeq) -> bool {
        if !self.has_rekeys.load(Ordering::Acquire) {
            return false;
        }
        let covers = |run: &EndedRun| run.key == *key && (run.first..=run.last).contains(&rowid);
        self.rekeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|commit| commit.seq > seen && commit.rows.iter().any(covers))
    }

    /// Drop the marks of versions no transaction can see: `oldest` is the oldest one running.
    pub(crate) fn prune(&self, oldest: impl FnOnce() -> u64) {
        if self.dead_mask.load(Ordering::Acquire) == 0
            && !self.has_moved.load(Ordering::Acquire)
            && !self.has_rekeys.load(Ordering::Acquire)
        {
            return;
        }
        let oldest = oldest();
        self.prune_with(oldest);
    }

    /// Drop marks whose horizon is `<= oldest` (caller computes `oldest` outside RowMarks locks).
    pub(crate) fn prune_with(&self, oldest: u64) {
        let mut mask = self.dead_mask.load(Ordering::Acquire);
        while mask != 0 {
            let s = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let shard = self.shard(s);
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            while let Some((_, ended)) = inner.dead.pop_front_if(|(horizon, _)| *horizon <= oldest) {
                for run in ended {
                    inner.clear(&run.key, run.first, run.last, &self.total_runs, &shard.has_rows);
                }
            }
            if inner.dead.is_empty() {
                self.dead_mask.fetch_and(!(1u64 << s), Ordering::Release);
            }
        }
        if self.has_rekeys.load(Ordering::Acquire) {
            let mut rekeys = self.rekeys.lock().unwrap_or_else(|e| e.into_inner());
            while rekeys.pop_front_if(|commit| commit.horizon <= oldest).is_some() {}
            if rekeys.is_empty() {
                self.has_rekeys.store(false, Ordering::Release);
            }
        }
        if self.has_moved.load(Ordering::Acquire) {
            let mut state = self.moved.lock().unwrap_or_else(|e| e.into_inner());
            while let Some((_, runs)) = state.moves.pop_front_if(|(horizon, _)| *horizon <= oldest) {
                for run in runs {
                    let Some(rows) = state.moved.get_mut(&run.key) else { continue };
                    rows.remove(&run.first);
                    if rows.is_empty() {
                        state.moved.remove(&run.key);
                    }
                }
            }
            if state.moves.is_empty() {
                self.has_moved.store(false, Ordering::Release);
            }
        }
    }

    fn forget_slots_in_shard(&self, s: usize, key: &StorageKey, first: u64, last: u64) {
        let shard = self.shard(s);
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.forget_slots(key, first, last, &self.total_runs, &shard.has_rows);
    }

    /// The slots `first..=last` hold no version any more.
    pub(crate) fn forget_slots(&self, key: &StorageKey, first: u64, last: u64) {
        if first > last {
            return;
        }
        let start_b = first >> BUCKET_SHIFT;
        let end_b = last >> BUCKET_SHIFT;
        if start_b == end_b {
            self.forget_slots_in_shard(hash_key_bucket(key, start_b), key, first, last);
            return;
        }
        let span = end_b.saturating_sub(start_b);
        if span >= SHARDS as u64 {
            for s in 0..SHARDS {
                self.forget_slots_in_shard(s, key, first, last);
            }
            return;
        }
        let mut seen = 0u64;
        for b in start_b..=end_b {
            let s = hash_key_bucket(key, b);
            let bit = 1u64 << s;
            if (seen & bit) == 0 {
                seen |= bit;
                self.forget_slots_in_shard(s, key, first, last);
            }
        }
    }

    fn forget_matching(&self, gone: impl Fn(&StorageKey) -> bool) {
        if self.has_moved.load(Ordering::Acquire) {
            let mut state = self.moved.lock().unwrap_or_else(|e| e.into_inner());
            state.moved.retain(|k, _| !gone(k));
        }
        if self.has_rekeys.load(Ordering::Acquire) {
            let mut rekeys = self.rekeys.lock().unwrap_or_else(|e| e.into_inner());
            for commit in rekeys.iter_mut() {
                commit.rows.retain(|run| !gone(&run.key));
            }
        }
        for shard in self.shards.iter() {
            if !shard.has_rows.load(Ordering::Acquire) {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.forget(&gone, &self.total_runs, &shard.has_rows);
        }
    }

    /// The storage no longer exists.
    pub(crate) fn forget_storage(&self, key: &StorageKey) {
        self.forget_matching(|k| k == key);
    }

    pub(crate) fn forget_branch(&self, branch: &BranchId) {
        self.forget_matching(|k| k.branch == *branch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: StorageKey = StorageKey { branch: BranchId([1; 16]), database: 5, relid: 16400, storage: 0 };

    fn mark(xmax: u64, cid: Option<u32>) -> Option<RowMark> {
        Some(RowMark { xmax, cid })
    }

    fn total_runs(marks: &RowMarks) -> usize {
        marks
            .shards
            .iter()
            .map(|s| s.inner.lock().unwrap_or_else(|e| e.into_inner()).runs)
            .sum()
    }

    fn group_counts(marks: &RowMarks) -> (usize, usize) {
        let mut g = 0;
        let mut ids = 0;
        for s in marks.shards.iter() {
            let inner = s.inner.lock().unwrap_or_else(|e| e.into_inner());
            g += inner.groups.len();
            ids += inner.group_ids.len();
        }
        (g, ids)
    }

    #[test]
    fn a_bulk_delete_is_one_run_and_can_be_split() {
        let marks = RowMarks::default();
        for slot in [1, 2, 3, 5, 4] {
            assert_eq!(marks.end_version(KEY, slot, 0, 10, 0, LockMode::ForNoKeyUpdate), 0);
        }
        assert_eq!(total_runs(&marks), 1);
        marks.finish(&[10], 11, Vec::new());
        // Rolled back, yet visible until another transaction overwrites it.
        assert_eq!(marks.get(&KEY, 3), mark(10, Some(0)));
        marks.lock_version(KEY, 3, 0, 12, &|x| x == 12, LockMode::ForUpdate);
        assert_eq!(total_runs(&marks), 3);
        assert_eq!([2, 3, 4, 6].map(|s| marks.get(&KEY, s).map(|m| m.xmax)), [Some(10), Some(12), Some(10), None]);
    }

    #[test]
    fn a_replacement_inherits_the_locks_still_held() {
        let marks = RowMarks::default();
        marks.lock_version(KEY, 1, 0, 10, &|x| x == 10, LockMode::ForUpdate);
        assert_eq!(marks.end_version(KEY, 1, 0, 10, 4, LockMode::ForNoKeyUpdate), 10);
        assert_eq!(marks.get(&KEY, 1), mark(10, Some(4)));
        // A finished locker leaves nothing to inherit.
        marks.lock_version(KEY, 2, 0, 10, &|x| x == 10, LockMode::ForUpdate);
        marks.finish(&[10], 11, Vec::new());
        assert_eq!(marks.end_version(KEY, 2, 0, 11, 0, LockMode::ForNoKeyUpdate), 0);
    }

    #[test]
    fn moved_rows_are_known_while_somebody_may_look_for_them() {
        let marks = RowMarks::default();
        let run = |first, last| EndedRun { xid: 10, key: KEY, first, last };
        marks.rows_moved(12, vec![run(3, 5), run(9, 9)]);
        assert_eq!([2, 3, 5, 6, 9].map(|r| marks.moved_away(&KEY, r)), [false, true, true, false, true]);
        marks.prune(|| 11);
        assert!(marks.moved_away(&KEY, 4));
        marks.prune(|| 12);
        assert!(!marks.moved_away(&KEY, 4));
        assert!(marks.moved.lock().unwrap().moved.is_empty());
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
    fn a_group_goes_once_no_row_names_it() {
        let marks = RowMarks::default();
        let lock = |slot, xid: u64| marks.lock_version(KEY, slot, 0, xid, &|x| x == xid, LockMode::ForShare);
        lock(1, 10);
        for xid in 11..100 {
            lock(1, xid);
            marks.finish(&[xid], xid + 1, Vec::new());
        }
        assert_eq!(group_counts(&marks), (1, 1));
        // Two rows name one group: it stays until both have moved on.
        lock(2, 10);
        lock(1, 100);
        lock(2, 100);
        assert_eq!(group_counts(&marks), (1, 1));
        lock(1, 101);
        assert_eq!(group_counts(&marks), (2, 2));
        marks.forget_storage(&KEY);
        assert_eq!(group_counts(&marks), (0, 0));
        assert_eq!(total_runs(&marks), 0);
    }

    #[test]
    fn a_replaced_version_tells_whether_its_key_stayed() {
        let marks = RowMarks::default();
        let own = |x: u64| x == 10;
        assert_eq!(marks.replaced(&KEY, 1), None);
        marks.end_version(KEY, 1, 0, 10, 0, LockMode::ForNoKeyUpdate);
        assert_eq!(marks.replaced(&KEY, 1), Some(Replaced { key_kept: true, running: true }));
        // Another transaction's key share lock leaves the version replaced.
        marks.lock_version(KEY, 1, 0, 11, &|x| x == 11, LockMode::ForKeyShare);
        assert_eq!(marks.get(&KEY, 1).and_then(|m| m.cid), Some(0));
        marks.finish(&[10], 11, Vec::new());
        assert_eq!(marks.replaced(&KEY, 1), Some(Replaced { key_kept: true, running: false }));
        // The own stronger lock counts, as in PostgreSQL.
        marks.lock_version(KEY, 2, 0, 10, &own, LockMode::ForUpdate);
        assert_eq!(marks.replaced(&KEY, 2), None);
        marks.end_version(KEY, 2, 0, 10, 1, LockMode::ForNoKeyUpdate);
        assert_eq!(marks.replaced(&KEY, 2), Some(Replaced { key_kept: false, running: true }));
    }

    #[test]
    fn committed_deletions_go_when_no_older_transaction_runs() {
        let marks = RowMarks::default();
        marks.end_version(KEY, 7, 0, 10, 0, LockMode::ForNoKeyUpdate);
        marks.finish(&[10], 12, vec![EndedRun { xid: 10, key: KEY, first: 7, last: 7 }]);
        marks.prune(|| 11);
        assert_eq!(marks.get(&KEY, 7), mark(10, Some(0)));
        marks.prune(|| 12);
        assert_eq!(marks.get(&KEY, 7), None);
        assert_eq!(total_runs(&marks), 0);
    }

    #[test]
    fn cross_bucket_ended_run_and_concurrent_updates_clean_up() {
        use std::sync::Arc;
        let marks = Arc::new(RowMarks::default());
        marks.end_version(KEY, 1, 0, 5, 0, LockMode::ForNoKeyUpdate);
        marks.end_version(KEY, 25, 0, 5, 0, LockMode::ForNoKeyUpdate);
        marks.finish(&[5], 20, vec![EndedRun { xid: 5, key: KEY, first: 1, last: 25 }]);
        marks.prune(|| 20);
        assert_eq!(marks.get(&KEY, 1), None);
        assert_eq!(marks.get(&KEY, 25), None);
        assert_eq!(total_runs(&marks), 0);

        let handles: Vec<_> = (0..8u64)
            .map(|tid| {
                let marks = Arc::clone(&marks);
                std::thread::spawn(move || {
                    for i in 0..200u64 {
                        let xid = 100 + tid * 1000 + i;
                        let slot = 1 + tid * 32 + (i % 16);
                        marks.end_version(KEY, slot, 0, xid, 0, LockMode::ForNoKeyUpdate);
                        assert!(marks.being_ended(&KEY, slot, &|x| x == 0));
                        marks.finish(&[xid], xid + 1, vec![EndedRun { xid, key: KEY, first: slot, last: slot }]);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        marks.prune(|| u64::MAX);
        assert_eq!(total_runs(&marks), 0);
        assert_eq!(marks.total_runs.load(Ordering::Relaxed), 0);
        assert_eq!(marks.dead_mask.load(Ordering::Acquire), 0);
    }
}
