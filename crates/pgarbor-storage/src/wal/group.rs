//! Leader/follower `WalGroupCommit` coordinator for `PGAWAL02` (amendment `storage-micro-wal-v2-ring`).
//!
//! Strict lock order:
//! `SequenceStore.entries -> writer -> slot_sync -> wal_group_mu -> wal -> write_mu -> {in_flight, deferred} -> {meta, state}`.
//!
//! Each leader drains up to `WAL_GROUP_MAX_FRAMES` (64) frames / `WAL_GROUP_MAX_BYTES` (16 MiB)
//! into one contiguous buffer, issues 1 `write_all_at` (2 if wrapping) + 1 `sync_with(method)`,
//! publishes `wal_durable_seq: AtomicU64`, and poisons both `wal` and the container (`58030`) on
//! any write or sync failure.

use super::ring::RingAppendResult;
use super::WalBackend;
use crate::container::handle::ContainerInner;
use crate::error;
use pgarbor_common::{CommitSeq, PgError, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Maximum frames coalesced by one leader flush.
pub const WAL_GROUP_MAX_FRAMES: usize = 64;
/// Maximum payload bytes coalesced by one leader flush.
pub const WAL_GROUP_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Result delivered to each follower after the leader completes its batch write + sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupCommitOutcome {
    Appended { durable_seq: CommitSeq, wake_checkpoint: bool },
    NeedsCheckpoint,
}

struct PendingFrame {
    commit_seq: CommitSeq,
    frame_bytes: Vec<u8>,
    done: Mutex<Option<Result<GroupCommitOutcome>>>,
    cv: Condvar,
}

pub(crate) struct GroupState {
    leader_active: bool,
    queue: VecDeque<Arc<PendingFrame>>,
}

/// Leader/follower WAL group commit coordinator attached to `ContainerInner` when `PGAWAL02` is active.
pub struct WalGroupCommit {
    mu: Mutex<GroupState>,
    wal_durable_seq: AtomicU64,
}

impl std::fmt::Debug for WalGroupCommit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalGroupCommit")
            .field("wal_durable_seq", &self.wal_durable_seq.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for WalGroupCommit {
    fn default() -> Self {
        Self::new()
    }
}

impl WalGroupCommit {
    pub fn new() -> Self {
        Self {
            mu: Mutex::new(GroupState {
                leader_active: false,
                queue: VecDeque::new(),
            }),
            wal_durable_seq: AtomicU64::new(0),
        }
    }

    /// Lock the group coordinator mutex (respecting `wal_group_mu -> wal`).
    pub(crate) fn lock_mu(&self) -> std::sync::MutexGuard<'_, GroupState> {
        self.mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Highest `CommitSeq` made durable through `WalGroupCommit` / `PGAWAL02`.
    pub fn durable_seq(&self) -> u64 {
        self.wal_durable_seq.load(Ordering::Acquire)
    }

    /// Advance the published durable sequence monotonically.
    pub(crate) fn publish_durable(&self, seq: CommitSeq) {
        self.wal_durable_seq.fetch_max(seq.0, Ordering::Release);
    }

    /// Reset published durable sequence (used when re-attaching a fresh WAL handle).
    pub(crate) fn set_durable(&self, seq: CommitSeq) {
        self.wal_durable_seq.store(seq.0, Ordering::Release);
    }

    /// Submit one pre-encoded 4 KiB-aligned `PGW2` commit frame into the leader/follower batcher.
    ///
    /// Followers sleep on their per-entry condvar while the leader drains up to
    /// [`WAL_GROUP_MAX_FRAMES`] / [`WAL_GROUP_MAX_BYTES`] and performs 1 `write_all_at`
    /// (2 if wrapping) + 1 `sync_with(method)`. On any write or sync failure, both the WAL and
    /// `poison_container` are poisoned so callers fail with `58030`.
    pub(crate) fn submit_encoded(
        &self,
        wal_mu: &Mutex<Option<WalBackend>>,
        commit_seq: CommitSeq,
        frame_bytes: Vec<u8>,
        on_poison: &dyn Fn(String),
        poison_err: &dyn Fn(&str) -> PgError,
    ) -> Result<GroupCommitOutcome> {
        let entry = Arc::new(PendingFrame {
            commit_seq,
            frame_bytes,
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        let is_leader = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.push_back(Arc::clone(&entry));
            if st.leader_active {
                false
            } else {
                st.leader_active = true;
                true
            }
        };

        if !is_leader {
            let mut done = entry.done.lock().unwrap_or_else(|e| e.into_inner());
            while done.is_none() {
                done = entry.cv.wait(done).unwrap_or_else(|e| e.into_inner());
            }
            return done.take().unwrap_or_else(|| {
                Err(PgError::internal("WAL group commit waiter woken without result"))
            });
        }

        // Leader loop: drain up to 64 frames / 16 MiB per I/O cycle.
        loop {
            let drained: Vec<Arc<PendingFrame>> = {
                let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                if st.queue.is_empty() {
                    st.leader_active = false;
                    break;
                }
                let mut batch = Vec::with_capacity(st.queue.len().min(WAL_GROUP_MAX_FRAMES));
                let mut bytes = 0usize;
                while let Some(front) = st.queue.front() {
                    let flen = front.frame_bytes.len();
                    if !batch.is_empty()
                        && (batch.len() >= WAL_GROUP_MAX_FRAMES
                            || bytes.saturating_add(flen) > WAL_GROUP_MAX_BYTES)
                    {
                        break;
                    }
                    if let Some(item) = st.queue.pop_front() {
                        bytes = bytes.saturating_add(flen);
                        batch.push(item);
                    }
                }
                batch
            };

            let mut sorted = drained;
            sorted.sort_by_key(|p| p.commit_seq);

            // Hold `wal` only during the batch write + sync (never holding `wal_group_mu`).
            let mut wal_guard = wal_mu.lock().unwrap_or_else(|e| e.into_inner());
            let mut encoded: Vec<(CommitSeq, Vec<u8>)> = sorted
                .iter()
                .map(|p| (p.commit_seq, p.frame_bytes.clone()))
                .collect();

            match wal_guard.as_mut() {
                Some(WalBackend::V2(ring)) => {
                    if let Some(reason) = ring.poison_reason().map(str::to_owned) {
                        drop(wal_guard);
                        let err = poison_err(&reason);
                        for p in sorted {
                            finish_entry(&p, Err(err.clone()));
                        }
                        self.drain_poisoned(&err);
                        break;
                    }
                    match ring.append_encoded_batch(&mut encoded) {
                        Ok((accepted, RingAppendResult::Appended { last_seq, wake_checkpoint })) => {
                            self.publish_durable(last_seq);
                            drop(wal_guard);
                            for (i, p) in sorted.into_iter().enumerate() {
                                if i < accepted {
                                    finish_entry(
                                        &p,
                                        Ok(GroupCommitOutcome::Appended {
                                            durable_seq: last_seq,
                                            wake_checkpoint,
                                        }),
                                    );
                                } else {
                                    finish_entry(&p, Ok(GroupCommitOutcome::NeedsCheckpoint));
                                }
                            }
                        }
                        Ok((_, RingAppendResult::NeedsCheckpoint)) => {
                            drop(wal_guard);
                            for p in sorted {
                                finish_entry(&p, Ok(GroupCommitOutcome::NeedsCheckpoint));
                            }
                        }
                        Err(e) => {
                            let poisoned = ring.is_poisoned();
                            let reason = ring
                                .poison_reason()
                                .map(str::to_owned)
                                .unwrap_or_else(|| e.message.clone());
                            drop(wal_guard);
                            if poisoned {
                                on_poison(format!("WAL group commit failed: {reason}"));
                                let err = poison_err(&reason);
                                for p in sorted {
                                    finish_entry(&p, Err(err.clone()));
                                }
                                self.drain_poisoned(&err);
                                break;
                            }
                            for p in sorted {
                                finish_entry(&p, Err(e.clone()));
                            }
                        }
                    }
                }
                _ => {
                    drop(wal_guard);
                    for p in sorted {
                        finish_entry(&p, Ok(GroupCommitOutcome::NeedsCheckpoint));
                    }
                }
            }
        }

        let mut done = entry.done.lock().unwrap_or_else(|e| e.into_inner());
        done.take().unwrap_or_else(|| {
            Err(PgError::internal("WAL group commit leader exited without result"))
        })
    }

    /// Submit one encoded frame through a container's `wal_group` + `wal`, poisoning both on I/O failure.
    pub fn submit_container(
        container: &crate::container::Container,
        commit_seq: CommitSeq,
        frame_bytes: Vec<u8>,
    ) -> Result<GroupCommitOutcome> {
        Self::submit_for_container(&container.inner, commit_seq, frame_bytes)
    }

    /// Submit one encoded frame through a container inner's `wal_group` + `wal`, poisoning both on I/O failure.
    pub(crate) fn submit_for_container(
        inner: &ContainerInner,
        commit_seq: CommitSeq,
        frame_bytes: Vec<u8>,
    ) -> Result<GroupCommitOutcome> {
        let path = inner.path.clone();
        inner.wal_group.submit_encoded(
            &inner.wal,
            commit_seq,
            frame_bytes,
            &|reason| inner.poison(reason),
            &|reason| error::poisoned(&path, reason),
        )
    }

    fn drain_poisoned(&self, err: &PgError) {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(p) = st.queue.pop_front() {
            finish_entry(&p, Err(err.clone()));
        }
        st.leader_active = false;
    }
}

fn finish_entry(entry: &PendingFrame, res: Result<GroupCommitOutcome>) {
    let mut done = entry.done.lock().unwrap_or_else(|e| e.into_inner());
    *done = Some(res);
    entry.cv.notify_one();
}
