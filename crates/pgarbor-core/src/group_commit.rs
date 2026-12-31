//! Group commit coordinator (`#138`, `docs/design/next-generation.md` §5,
//! `contracts/amendments/core-group-commit.md`).
//!
//! Modeled after PostgreSQL 18.7's commit-flush batching and group leader handoff:
//! - `src/backend/access/transam/xlog.c`: `XLogFlush` (leader election + `CommitDelay` /
//!   `CommitSiblings` gating so single-client workloads pay zero wait latency).
//! - `src/backend/storage/ipc/procarray.c`: `MinimumActiveBackends` (count other active writing
//!   sessions not blocked on locks) and `ProcArrayGroupClearXid` (collect waiting members and wake
//!   followers after releasing shared locks).
//!
//! # Protocol
//! 1. Committing threads enter `GroupCommit::commit` without holding `SequenceStore.entries` or
//!    the container writer mutex.
//! 2. If no leader is active, the caller becomes leader; otherwise it pushes a `CommitSlot` onto
//!    the bounded queue and waits on its slot condvar (on `wasm32`, the single-threaded path runs
//!    directly with no condvar blocking).
//! 3. The leader drains any already-queued committers up to `MAX_BATCH_SIZE`. When `SyncMode::Full`
//!    and `minimum_active_backends` sees at least `COMMIT_SIBLINGS` other active writer sessions
//!    outside the batch, it coalesces for up to `COMMIT_DELAY` (200 µs), waking early as soon as
//!    the batch fills or no other active writers remain.
//! 4. Strict lock order: `SequenceStore.entries` (only kept held across `w.commit()` when at least
//!    one scope has pending sequence ceilings) BEFORE `container.begin_write()`.
//! 5. Inside ONE `WriteTxn`, apply each member sequentially: take `w.checkpoint()`, call
//!    `save_slot_counters()` + `apply_commit_with_pending(..., &[], &mut w)`, and on success call
//!    `w.freeze_private()` so later members cannot overwrite or reuse earlier members' CoW pages.
//!    On member error, call `w.rollback_to(cp)` to discard only that member's changes.
//! 6. Flush remaining pending sequence ceilings per touched/requested `(branch, database)` scope
//!    (excluding sequence keys written by succeeded members in the same batch so `ALTER SEQUENCE
//!    RESTART` and `DROP SEQUENCE` are never overwritten by stale `pending_persist`).
//! 7. ONE `sync_data` + ONE superblock slot write + ONE `sync_data` commits the entire batch.
//! 8. Update `SequenceStore` (clear flushed pending ceilings and invalidate written sequence keys)
//!    and drop `entries` before waking members and handing leadership to the next queued waiter.
//! 9. Each member thread finishes its own post-durability hooks (SSI finish, slot counters, version
//!    cleanup, storage change publication, lock release, activity clear) with its exact outcome.
#[cfg(not(target_arch = "wasm32"))]
use crate::engine::Engine;
use crate::txn::Txn;
use crate::types::CommitOutcome;
#[cfg(not(target_arch = "wasm32"))]
use crate::types::SessionId;
use pgarbor_common::{BranchId, Oid, RelId, Result};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_arch = "wasm32")]
use std::sync::Arc;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::time::Instant;

#[path = "group_commit_apply.rs"]
mod apply;
#[path = "group_commit_batch.rs"]
mod batch;
#[cfg(not(target_arch = "wasm32"))]
#[path = "group_commit_native.rs"]
mod native;
#[cfg(test)]
#[path = "group_commit_tests.rs"]
mod tests;

use batch::execute_batch;

/// Pre-encoded `pgarbor_common::stats_keys::own_stats_stamp_key()` (space 3 + `cat:stats:own`).
const OWN_STATS_STAMP_KEY: [u8; 17] = [
    0, 0, 0, 3, b'c', b'a', b't', b':', b's', b't', b'a', b't', b's', b':', b'o', b'w', b'n',
];

/// Maximum consecutive deferred batches drained by one leader before handing leadership off.
/// Only coalesce groups with keys up to this length so oversized-key errors stay isolated per member.
const MAX_COALESCED_KEY_LEN: usize = 512;

/// Maximum transactions coalesced into one `WriteTxn`.
pub const MAX_BATCH_SIZE: usize = 64;

/// Maximum pre-commit coalesce wait when `SyncMode::Full` and active writer siblings exist.
pub const COMMIT_DELAY: Duration = Duration::from_micros(200);

/// Per-arrival idle gap before flushing an incomplete multi-client `SyncMode::Full` batch so
/// waking siblings returning over loopback TCP coalesce into one wave instead of phase-locking
/// into alternating half-size batches.
pub const COMMIT_GAP: Duration = Duration::from_micros(500);

/// Hard cap on total pre-commit coalesce waiting for one `SyncMode::Full` batch.
pub const COMMIT_DELAY_MAX: Duration = Duration::from_micros(1500);

/// Rolling window during which recently committing `SyncMode::Full` sessions count toward the
/// expected concurrent writer target (bridging the brief `backend_xid = None` round-trip gap).
#[cfg(not(target_arch = "wasm32"))]
const RECENT_SYNC_WINDOW: Duration = Duration::from_millis(25);

/// Minimum number of other active writer sessions outside the current batch required to wait
/// `COMMIT_DELAY` (PG `commit_siblings` heuristic).
pub const COMMIT_SIBLINGS: usize = 1;

/// Per-session `commit_delay` and `commit_siblings` tuning (PG 18.7 `xlog.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitTuning {
    pub delay_us: u32,
    pub siblings: u32,
}

impl Default for CommitTuning {
    fn default() -> Self {
        Self { delay_us: 0, siblings: 5 }
    }
}

/// Snapshot of group-commit counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupCommitStats {
    pub batches: u64,
    pub commits: u64,
    pub max_batch: u64,
    pub isolated_errors: u64,
}

#[derive(Debug)]
struct CommitRequest {
    txn: Txn,
    seq_relids: Vec<RelId>,
    only_pending: bool,
}

#[derive(Debug)]
struct CommitResult {
    txn: Txn,
    saved_slots: Vec<(RelId, u64)>,
    outcome: Result<CommitOutcome>,
}

#[derive(Debug)]
struct GroupCommitCounters {
    batches: AtomicU64,
    commits: AtomicU64,
    max_batch: AtomicU64,
    isolated_errors: AtomicU64,
}

impl Default for GroupCommitCounters {
    fn default() -> Self {
        Self {
            batches: AtomicU64::new(0),
            commits: AtomicU64::new(0),
            max_batch: AtomicU64::new(0),
            isolated_errors: AtomicU64::new(0),
        }
    }
}

impl GroupCommitCounters {
    fn record_batch(&self, size: usize, committed: usize) {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.commits.fetch_add(committed as u64, Ordering::Relaxed);
        let sz = size as u64;
        let _ = self.max_batch.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            (sz > cur).then_some(sz)
        });
    }

    fn record_isolated_error(&self) {
        self.isolated_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> GroupCommitStats {
        GroupCommitStats {
            batches: self.batches.load(Ordering::Relaxed),
            commits: self.commits.load(Ordering::Relaxed),
            max_batch: self.max_batch.load(Ordering::Relaxed),
            isolated_errors: self.isolated_errors.load(Ordering::Relaxed),
        }
    }
}

/// Complete a single member on its own thread once the batch has finished (or been aborted).
fn finalize_member(res: CommitResult) -> Result<CommitOutcome> {
    let CommitResult { mut txn, saved_slots, outcome } = res;
    match outcome {
        Ok(CommitOutcome::Committed { seq }) => txn.finish_committed(seq, &saved_slots),
        Ok(CommitOutcome::RolledBack) => Ok(CommitOutcome::RolledBack),
        Err(e) => {
            txn.abandon_commit();
            Err(e)
        }
    }
}

type HashMapScope = BTreeMap<(BranchId, Oid), u64>;

/// PG 18.7 `src/backend/storage/ipc/procarray.c`: `MinimumActiveBackends`.
///
/// Counts other sessions (not already in `batch_sessions`) that hold an assigned write XID and are
/// not blocked waiting on a lock. Lock order when called with `GroupCommit.state` held:
/// `GroupCommit.state -> SessionRegistry.sessions -> SessionShared.activity`.
#[cfg(not(target_arch = "wasm32"))]
fn minimum_active_backends(engine: &Engine, batch_sessions: &[SessionId], min: usize) -> bool {
    if min == 0 {
        return true;
    }
    let sessions = engine.sessions().sessions.read().unwrap_or_else(|e| e.into_inner());
    let mut count = 0usize;
    for session in sessions.values() {
        if batch_sessions.contains(&session.id) {
            continue;
        }
        let activity = session.activity.lock().unwrap_or_else(|e| e.into_inner());
        if activity.backend_xid.is_none() {
            continue;
        }
        if activity.wait.is_some() {
            continue;
        }
        count += 1;
        if count >= min {
            return true;
        }
    }
    false
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use pgarbor_common::PgError;

    /// Single-threaded wasm32 path: skips condvar blocking entirely.
    #[derive(Debug, Default)]
    pub struct GroupCommit {
        counters: GroupCommitCounters,
    }

    impl GroupCommit {
        pub fn new() -> GroupCommit {
            GroupCommit::default()
        }

        pub fn stats(&self) -> GroupCommitStats {
            self.counters.snapshot()
        }

        #[cfg(test)]
        pub(super) fn counters(&self) -> &GroupCommitCounters {
            &self.counters
        }

        pub(crate) fn commit(&self, txn: Txn, seq_relids: Vec<RelId>, only_pending: bool) -> Result<CommitOutcome> {
            let engine = Arc::clone(&txn.engine);
            let mut results = execute_batch(&engine, &self.counters, vec![CommitRequest { txn, seq_relids, only_pending }]);
            let res = results
                .pop()
                .ok_or_else(|| PgError::internal("group commit batch missing result"))?;
            finalize_member(res)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::GroupCommit;
#[cfg(target_arch = "wasm32")]
pub use wasm::GroupCommit;
