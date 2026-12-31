//! Sharded storage primitives and `ShardInner` run-table operations extracted from `rowmarks.rs`.
use super::{EndedRun, RowMark, StorageKey};
use crate::locks::mode::LockMode;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Runs kept for finished transactions. Past it they are dropped, which reads as PostgreSQL's VACUUM
/// having frozen the rows: `xmax` 0.
pub(super) const MAX_SETTLED_RUNS: usize = 1 << 16;

/// Number of row shards and running-xid shards (must stay 64 to fit `dead_mask: AtomicU64`).
pub(super) const SHARDS: usize = 64;

/// 8 slots per shard bucket: keeps small contiguous edits in one run while spreading even small
/// tables across many shards.
pub(super) const BUCKET_SHIFT: u32 = 3;
pub(super) const BUCKET_SIZE: u64 = 1 << BUCKET_SHIFT;

#[inline]
pub(super) fn hash_key_bucket(key: &StorageKey, bucket: u64) -> usize {
    let mut h = bucket.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (key.relid as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= (key.database as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= key.storage.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= u64::from_le_bytes([
        key.branch.0[0], key.branch.0[1], key.branch.0[2], key.branch.0[3],
        key.branch.0[4], key.branch.0[5], key.branch.0[6], key.branch.0[7],
    ]);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    (h as usize) & (SHARDS - 1)
}

#[inline]
pub(super) fn shard_of_slot(key: &StorageKey, slot: u64) -> usize {
    hash_key_bucket(key, slot >> BUCKET_SHIFT)
}

#[inline]
pub(super) fn running_shard_of(xid: u64) -> usize {
    (xid as usize) & (SHARDS - 1)
}

/// Split `run` across shard-aligned `BUCKET_SIZE` boundaries so each piece lives in one shard.
pub(super) fn split_run_by_bucket(run: EndedRun, mut f: impl FnMut(usize, EndedRun)) {
    let mut cur = run.first;
    while cur <= run.last {
        let bucket = cur >> BUCKET_SHIFT;
        let bucket_end = (bucket + 1).saturating_mul(BUCKET_SIZE).saturating_sub(1);
        let piece_end = run.last.min(bucket_end);
        let shard = hash_key_bucket(&run.key, bucket);
        f(shard, EndedRun { xid: run.xid, key: run.key, first: cur, last: piece_end });
        if piece_end == u64::MAX {
            break;
        }
        cur = piece_end + 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) last: u64,
    pub(super) mark: RowMark,
    pub(super) holder: Holder,
    /// The command of an ender that rolled back, kept by the locks taken after it (PG `t_cid`,
    /// which a row lock never writes).
    pub(super) left: Option<u32>,
}

/// What `mark.xmax` of a run names. Group ids and transaction ids are both small numbers, so the number alone
/// does not tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Holder {
    /// The transaction, which holds this row lock.
    Lock(LockMode),
    /// The transaction, which deleted or replaced the version under this row lock: `ForNoKeyUpdate` when
    /// the replacement has the same key.
    Ended(LockMode),
    /// A group of lockers, with or without a command that ended the version.
    Group,
}

/// Transactions that lock one row together, and the number of runs naming them.
#[derive(Debug)]
pub(super) struct Group {
    pub(super) members: Vec<(u64, LockMode)>,
    pub(super) runs: usize,
}

#[derive(Debug, Default)]
pub(super) struct ShardInner {
    pub(super) rows: HashMap<StorageKey, BTreeMap<u64, Run>>,
    pub(super) runs: usize,
    /// Groups of transactions that lock one row together (PG MultiXact), by group id.
    pub(super) groups: HashMap<u64, Group>,
    /// The id of each group in `groups`.
    pub(super) group_ids: HashMap<Vec<(u64, LockMode)>, u64>,
    /// Ended versions of committed transactions falling in this shard.
    pub(super) dead: VecDeque<(u64, Vec<EndedRun>)>,
}

#[repr(align(128))]
#[derive(Debug, Default)]
pub(super) struct RowShard {
    pub(super) has_rows: AtomicBool,
    pub(super) inner: Mutex<ShardInner>,
}

#[repr(align(128))]
#[derive(Debug, Default)]
pub(super) struct RunningShard {
    set: Mutex<HashSet<u64>>,
}

#[derive(Debug)]
pub(super) struct RunningSet {
    shards: Box<[RunningShard]>,
}

impl Default for RunningSet {
    fn default() -> Self {
        let shards: Vec<RunningShard> = std::iter::repeat_with(RunningShard::default).take(SHARDS).collect();
        RunningSet { shards: shards.into_boxed_slice() }
    }
}

impl RunningSet {
    #[inline]
    pub(super) fn contains(&self, xid: u64) -> bool {
        if xid == 0 {
            return false;
        }
        self.shards[running_shard_of(xid)]
            .set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&xid)
    }

    #[inline]
    pub(super) fn insert(&self, xid: u64) {
        self.shards[running_shard_of(xid)]
            .set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(xid);
    }

    #[inline]
    pub(super) fn remove(&self, xid: u64) {
        self.shards[running_shard_of(xid)]
            .set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&xid);
    }
}

impl ShardInner {
    pub(super) fn get(&self, key: &StorageKey, slot: u64) -> Option<Run> {
        let (_, run) = self.rows.get(key)?.range(..=slot).next_back()?;
        (run.last >= slot).then_some(*run)
    }

    pub(super) fn set(
        &mut self,
        key: StorageKey,
        slot: u64,
        mark: RowMark,
        holder: Holder,
        total_runs: &AtomicUsize,
        has_rows: &AtomicBool,
    ) {
        let left = match mark.cid {
            Some(_) => None,
            None => self.get(&key, slot).and_then(|run| run.mark.cid.or(run.left)),
        };
        let new = Run { last: slot, mark, holder, left };
        // Before the old mark goes, which may name the same group.
        self.acquire(&new);
        let prev_runs = self.runs;
        self.clear_inner(&key, slot, slot);
        let rows = self.rows.entry(key).or_default();
        let (mut first, mut run) = (slot, new);
        let same = |other: &Run| other.mark == mark && other.holder == holder && other.left == left;
        let mut merged = Vec::new();
        let bucket_start = (slot >> BUCKET_SHIFT) << BUCKET_SHIFT;
        let bucket_end = ((slot >> BUCKET_SHIFT) + 1)
            .saturating_mul(BUCKET_SIZE)
            .saturating_sub(1);
        let before = rows.range(bucket_start..slot).next_back().map(|(k, r)| (*k, *r));
        if let Some((start, _)) = before.filter(|(_, r)| r.last + 1 == slot && same(r)) {
            merged.extend(rows.remove(&start));
            self.runs -= 1;
            first = start;
        }
        if slot < bucket_end
            && let Some(next) = slot
                .checked_add(1)
                .and_then(|s| rows.get(&s).copied().map(|r| (s, r)))
                .filter(|(_, r)| same(r))
        {
            merged.extend(rows.remove(&next.0));
            self.runs -= 1;
            run.last = next.1.last;
        }
        rows.insert(first, run);
        self.runs += 1;
        for gone in &merged {
            self.release(gone);
        }
        has_rows.store(true, Ordering::Release);
        update_total_runs(total_runs, prev_runs, self.runs);
    }

    /// One more run names the group of `run`, if it names one.
    fn acquire(&mut self, run: &Run) {
        if run.holder == Holder::Group
            && let Some(group) = self.groups.get_mut(&run.mark.xmax)
        {
            group.runs += 1;
        }
    }

    /// `run` is gone. A group no run names any more goes with it.
    fn release(&mut self, run: &Run) {
        if run.holder != Holder::Group {
            return;
        }
        let Some(group) = self.groups.get_mut(&run.mark.xmax) else { return };
        group.runs -= 1;
        if group.runs == 0
            && let Some(group) = self.groups.remove(&run.mark.xmax)
        {
            self.group_ids.remove(&group.members);
        }
    }

    fn clear_inner(&mut self, key: &StorageKey, first: u64, last: u64) {
        let Some(rows) = self.rows.get_mut(key) else { return };
        let start = rows.range(..=first).next_back().filter(|(_, r)| r.last >= first).map_or(first, |(k, _)| *k);
        let hit: Vec<(u64, Run)> = rows.range(start..=last).map(|(k, r)| (*k, *r)).collect();
        let mut kept = Vec::new();
        for &(from, run) in &hit {
            rows.remove(&from);
            self.runs -= 1;
            if from < first {
                let head = Run { last: first - 1, ..run };
                rows.insert(from, head);
                kept.push(head);
            }
            if run.last > last {
                rows.insert(last + 1, run);
                kept.push(run);
            }
        }
        self.runs += kept.len();
        if rows.is_empty() {
            self.rows.remove(key);
        }
        for piece in &kept {
            self.acquire(piece);
        }
        for (_, gone) in &hit {
            self.release(gone);
        }
    }

    /// Drop the marks of the slots `first..=last` and keep global accounting in sync.
    pub(super) fn clear(
        &mut self,
        key: &StorageKey,
        first: u64,
        last: u64,
        total_runs: &AtomicUsize,
        has_rows: &AtomicBool,
    ) {
        let prev_runs = self.runs;
        self.clear_inner(key, first, last);
        if self.rows.is_empty() {
            has_rows.store(false, Ordering::Release);
        }
        update_total_runs(total_runs, prev_runs, self.runs);
    }

    /// Drop marks of slots `first..=last` and trim queued dead runs touching that range.
    pub(super) fn forget_slots(
        &mut self,
        key: &StorageKey,
        first: u64,
        last: u64,
        total_runs: &AtomicUsize,
        has_rows: &AtomicBool,
    ) {
        self.clear(key, first, last, total_runs, has_rows);
        // Nor may marks waiting to be dropped touch the versions that come next.
        for (_, ended) in &mut self.dead {
            if !ended.iter().any(|r| r.key == *key && r.first <= last && r.last >= first) {
                continue;
            }
            for run in std::mem::take(ended) {
                if run.key != *key || run.first > last || run.last < first {
                    ended.push(run);
                    continue;
                }
                if run.first < first {
                    ended.push(EndedRun { key: run.key, first: run.first, last: first - 1, xid: run.xid });
                }
                if run.last > last {
                    ended.push(EndedRun { key: run.key, first: last + 1, last: run.last, xid: run.xid });
                }
            }
        }
    }

    /// Row locks running transactions hold on the version, from its mark. Whoever ended it holds one too.
    pub(super) fn holders(&self, run: Option<Run>, running: &RunningSet) -> Vec<(u64, LockMode)> {
        let Some(run) = run else { return Vec::new() };
        let mut held = match run.holder {
            Holder::Lock(mode) | Holder::Ended(mode) => vec![(run.mark.xmax, mode)],
            Holder::Group => self.groups.get(&run.mark.xmax).map_or_else(Vec::new, |g| g.members.clone()),
        };
        held.retain(|(xid, _)| running.contains(*xid));
        held
    }

    pub(super) fn group(&mut self, members: Vec<(u64, LockMode)>, next_group: &AtomicU64) -> u64 {
        if let Some(id) = self.group_ids.get(&members) {
            return *id;
        }
        let id = next_group.fetch_add(1, Ordering::Relaxed) + 1;
        self.group_ids.insert(members.clone(), id);
        self.groups.insert(id, Group { members, runs: 0 });
        id
    }

    /// Forget settled marks in this shard when total runs across all shards exceed `MAX_SETTLED_RUNS`.
    pub(super) fn limit(&mut self, running: &RunningSet, total_runs: &AtomicUsize, has_rows: &AtomicBool) {
        if self.runs == 0 || total_runs.load(Ordering::Relaxed) <= MAX_SETTLED_RUNS {
            return;
        }
        let prev_runs = self.runs;
        let groups = &self.groups;
        let mut gone = Vec::new();
        for rows in self.rows.values_mut() {
            rows.retain(|_, r| {
                let keep = if r.holder == Holder::Group {
                    groups
                        .get(&r.mark.xmax)
                        .is_some_and(|g| g.members.iter().any(|(x, _)| running.contains(*x)))
                } else {
                    running.contains(r.mark.xmax)
                };
                if !keep {
                    gone.push(*r);
                }
                keep
            });
        }
        self.rows.retain(|_, rows| !rows.is_empty());
        self.runs -= gone.len();
        for run in &gone {
            self.release(run);
        }
        if self.rows.is_empty() {
            has_rows.store(false, Ordering::Release);
        }
        update_total_runs(total_runs, prev_runs, self.runs);
    }

    /// Drop every mark of the storages `gone` picks.
    pub(super) fn forget(
        &mut self,
        gone: &dyn Fn(&StorageKey) -> bool,
        total_runs: &AtomicUsize,
        has_rows: &AtomicBool,
    ) {
        let prev_runs = self.runs;
        let keys: Vec<StorageKey> = self.rows.keys().filter(|k| gone(k)).copied().collect();
        for key in keys {
            for run in self.rows.remove(&key).into_iter().flat_map(BTreeMap::into_values) {
                self.runs -= 1;
                self.release(&run);
            }
        }
        if self.rows.is_empty() {
            has_rows.store(false, Ordering::Release);
        }
        update_total_runs(total_runs, prev_runs, self.runs);
    }
}

#[inline]
fn update_total_runs(total_runs: &AtomicUsize, prev: usize, cur: usize) {
    if cur > prev {
        total_runs.fetch_add(cur - prev, Ordering::Relaxed);
    } else if prev > cur {
        total_runs.fetch_sub(prev - cur, Ordering::Relaxed);
    }
}
