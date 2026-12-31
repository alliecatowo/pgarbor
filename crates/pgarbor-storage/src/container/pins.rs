//! In-process snapshot pin table (STORE-13). CONTRACT. Fully implemented.
//!
//! Every live `Snapshot` holds a `PinGuard` for its `CommitSeq`. In format v1 (append-only, pages
//! never overwritten in place, compaction writes a new file while old snapshots keep the old
//! `Pager` alive) pins are NOT needed for safety; they exist for introspection (`doctor`, "oldest
//! active reader") and as the hook a future in-place free-space reuse (STORE-15 phase 2) must
//! consult: a page freed at commit `c` may only be reused once `oldest() > c`.
//! Pins are process-local because a container file has exactly one owning process (STORE-12).
//!
//! Sharded across cache-line-aligned per-thread buckets so concurrent `Snapshot` creation/drop
//! touches zero shared mutexes or `Arc` refcount cache lines while keeping `oldest()`, `active()`,
//! and `list()` exact at all times.
use pgarbor_common::CommitSeq;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const PIN_SHARDS: usize = 64;
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

std::thread_local! {
    static THREAD_SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & (PIN_SHARDS - 1);
}

#[inline]
fn thread_shard_idx() -> usize {
    THREAD_SHARD.try_with(|&idx| idx).unwrap_or(0)
}

#[derive(Debug, Default)]
struct ShardState {
    /// Fast slot for the common case where one commit sequence dominates a shard.
    hot_seq: u64,
    hot_count: usize,
    overflow: BTreeMap<u64, usize>,
}

impl ShardState {
    #[inline]
    fn add(&mut self, seq: u64) {
        if self.hot_count == 0 {
            self.hot_seq = seq;
            self.hot_count = 1;
        } else if self.hot_seq == seq {
            self.hot_count += 1;
        } else {
            *self.overflow.entry(seq).or_insert(0) += 1;
        }
    }

    #[inline]
    fn remove(&mut self, seq: u64) {
        if self.hot_count > 0 && self.hot_seq == seq {
            self.hot_count -= 1;
        } else if let Some(c) = self.overflow.get_mut(&seq) {
            *c -= 1;
            if *c == 0 {
                self.overflow.remove(&seq);
            }
        }
    }

    fn oldest(&self) -> Option<u64> {
        let hot = (self.hot_count > 0).then_some(self.hot_seq);
        let ov = self.overflow.keys().next().copied();
        match (hot, ov) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn active(&self) -> usize {
        self.hot_count + self.overflow.values().sum::<usize>()
    }

    fn merge_into(&self, out: &mut BTreeMap<u64, usize>) {
        if self.hot_count > 0 {
            *out.entry(self.hot_seq).or_insert(0) += self.hot_count;
        }
        for (&seq, &cnt) in &self.overflow {
            *out.entry(seq).or_insert(0) += cnt;
        }
    }
}

/// 128-byte aligned to avoid false sharing on both Apple Silicon and x86-64.
#[repr(align(128))]
#[derive(Debug, Default)]
struct PinShard {
    state: Mutex<ShardState>,
}

// CONTRACT
#[derive(Clone, Debug)]
pub struct PinTable {
    shards: Arc<[Arc<PinShard>]>,
}

impl Default for PinTable {
    fn default() -> Self {
        let shards: Vec<Arc<PinShard>> =
            std::iter::repeat_with(|| Arc::new(PinShard::default())).take(PIN_SHARDS).collect();
        PinTable { shards: Arc::from(shards) }
    }
}

// CONTRACT
/// Releases its pin on drop.
#[derive(Debug)]
pub struct PinGuard {
    shard: Arc<PinShard>,
    seq: u64,
}

impl PinGuard {
    pub fn commit_seq(&self) -> CommitSeq {
        CommitSeq(self.seq)
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut s = self.shard.state.lock().unwrap_or_else(|e| e.into_inner());
        s.remove(self.seq);
    }
}

impl PinTable {
    pub fn new() -> PinTable {
        PinTable::default()
    }
    pub fn pin(&self, seq: CommitSeq) -> PinGuard {
        let shard = &self.shards[thread_shard_idx()];
        {
            let mut s = shard.state.lock().unwrap_or_else(|e| e.into_inner());
            s.add(seq.0);
        }
        PinGuard { shard: Arc::clone(shard), seq: seq.0 }
    }
    /// Oldest pinned commit, if any reader is active.
    pub fn oldest(&self) -> Option<CommitSeq> {
        let mut best: Option<u64> = None;
        for shard in self.shards.iter() {
            let s = shard.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seq) = s.oldest() {
                best = Some(best.map_or(seq, |cur| cur.min(seq)));
            }
        }
        best.map(CommitSeq)
    }
    /// Total live pins.
    pub fn active(&self) -> usize {
        let mut total = 0usize;
        for shard in self.shards.iter() {
            let s = shard.state.lock().unwrap_or_else(|e| e.into_inner());
            total += s.active();
        }
        total
    }
    /// `(commit_seq, count)` ascending.
    pub fn list(&self) -> Vec<(CommitSeq, usize)> {
        let mut merged: BTreeMap<u64, usize> = BTreeMap::new();
        for shard in self.shards.iter() {
            let s = shard.state.lock().unwrap_or_else(|e| e.into_inner());
            s.merge_into(&mut merged);
        }
        merged.into_iter().map(|(s, c)| (CommitSeq(s), c)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_count() {
        let t = PinTable::new();
        let a = t.pin(CommitSeq(3));
        let b = t.pin(CommitSeq(5));
        let c = t.pin(CommitSeq(3));
        assert_eq!(t.oldest(), Some(CommitSeq(3)));
        assert_eq!(t.active(), 3);
        assert_eq!(t.list(), vec![(CommitSeq(3), 2), (CommitSeq(5), 1)]);
        drop(a);
        drop(c);
        assert_eq!(t.oldest(), Some(CommitSeq(5)));
        drop(b);
        assert_eq!(t.oldest(), None);
        assert_eq!(t.active(), 0);
    }

    #[test]
    fn pins_concurrent_threads_are_exact() {
        let t = PinTable::new();
        let handles: Vec<_> = (1..=8u64)
            .map(|id| {
                let t = t.clone();
                std::thread::spawn(move || {
                    let mut guards = Vec::with_capacity(64);
                    for i in 0..64u64 {
                        guards.push(t.pin(CommitSeq(id * 10 + (i % 3))));
                    }
                    assert!(t.active() >= 64);
                    drop(guards);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(t.active(), 0);
        assert_eq!(t.oldest(), None);
        assert!(t.list().is_empty());
    }
}
