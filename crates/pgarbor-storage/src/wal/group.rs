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

struct PendingWaiter {
    done: Mutex<Option<Result<GroupCommitOutcome>>>,
    cv: Condvar,
}

struct QueuedFrame {
    commit_seq: CommitSeq,
    frame_bytes: Vec<u8>,
    waiter: Arc<PendingWaiter>,
}

pub(crate) struct GroupState {
    leader_active: bool,
    queue: VecDeque<QueuedFrame>,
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
            .finish_non_exhaustive()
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

    #[cfg(test)]
    pub(crate) fn state_snapshot(&self) -> (bool, usize) {
        let st = self.lock_mu();
        (st.leader_active, st.queue.len())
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
        let waiter = Arc::new(PendingWaiter {
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        let entry = Arc::clone(&waiter);
        let is_leader = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.push_back(QueuedFrame {
                commit_seq,
                frame_bytes,
                waiter,
            });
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

        self.run_leader_loop(wal_mu, on_poison, poison_err);

        let mut done = entry.done.lock().unwrap_or_else(|e| e.into_inner());
        done.take().unwrap_or_else(|| {
            Err(PgError::internal("WAL group commit leader exited without result"))
        })
    }

    /// Leader loop: drain up to 64 frames / 16 MiB per I/O cycle until queue is empty.
    fn run_leader_loop(
        &self,
        wal_mu: &Mutex<Option<WalBackend>>,
        on_poison: &dyn Fn(String),
        poison_err: &dyn Fn(&str) -> PgError,
    ) {
        loop {
            let mut sorted: Vec<QueuedFrame> = {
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

            sorted.sort_by_key(|p| p.commit_seq);

            // Hold `wal` only during the batch write + sync (never holding `wal_group_mu`).
            let mut wal_guard = wal_mu.lock().unwrap_or_else(|e| e.into_inner());

            match wal_guard.as_mut() {
                Some(WalBackend::V2(ring)) => {
                    if let Some(reason) = ring.poison_reason().map(str::to_owned) {
                        drop(wal_guard);
                        let err = poison_err(&reason);
                        for p in sorted {
                            finish_entry(&p.waiter, Err(err.clone()));
                        }
                        self.drain_poisoned(&err);
                        break;
                    }
                    // Isolate stale/duplicate commit_seq frames cleanly so valid siblings proceed,
                    // moving frame_bytes by ownership without cloning.
                    let mut expected_seq = ring.last_commit_seq();
                    let page_size = ring.header().page_size;
                    let mut encoded: Vec<(CommitSeq, Vec<u8>)> = Vec::with_capacity(sorted.len());
                    let mut valid_waiters: Vec<Arc<PendingWaiter>> = Vec::with_capacity(sorted.len());
                    let mut rejected: Vec<(Arc<PendingWaiter>, PgError)> = Vec::new();
                    for item in sorted {
                        if let Err(err) = crate::wal::ring_codec::validate_v2_commit_frame_buf(&item.frame_bytes, item.commit_seq, page_size) {
                            rejected.push((item.waiter, err));
                        } else if item.commit_seq <= expected_seq {
                            let err = PgError::internal(format!(
                                "WAL commit_seq {} must be strictly greater than {}",
                                item.commit_seq.0, expected_seq.0
                            ));
                            rejected.push((item.waiter, err));
                        } else {
                            expected_seq = item.commit_seq;
                            encoded.push((item.commit_seq, item.frame_bytes));
                            valid_waiters.push(item.waiter);
                        }
                    }
                    if encoded.is_empty() {
                        drop(wal_guard);
                        for (waiter, err) in rejected {
                            finish_entry(&waiter, Err(err));
                        }
                        continue;
                    }
                    match ring.append_encoded_batch(&mut encoded) {
                        Ok((accepted, RingAppendResult::Appended { last_seq, wake_checkpoint })) => {
                            self.publish_durable(last_seq);
                            drop(wal_guard);
                            for (waiter, err) in rejected {
                                finish_entry(&waiter, Err(err));
                            }
                            for (i, waiter) in valid_waiters.into_iter().enumerate() {
                                if i < accepted {
                                    finish_entry(
                                        &waiter,
                                        Ok(GroupCommitOutcome::Appended {
                                            durable_seq: last_seq,
                                            wake_checkpoint,
                                        }),
                                    );
                                } else {
                                    finish_entry(&waiter, Ok(GroupCommitOutcome::NeedsCheckpoint));
                                }
                            }
                        }
                        Ok((_, RingAppendResult::NeedsCheckpoint)) => {
                            drop(wal_guard);
                            for (waiter, err) in rejected {
                                finish_entry(&waiter, Err(err));
                            }
                            for waiter in valid_waiters {
                                finish_entry(&waiter, Ok(GroupCommitOutcome::NeedsCheckpoint));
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
                                for (waiter, _) in rejected {
                                    finish_entry(&waiter, Err(err.clone()));
                                }
                                for waiter in valid_waiters {
                                    finish_entry(&waiter, Err(err.clone()));
                                }
                                self.drain_poisoned(&err);
                                break;
                            }
                            for (waiter, err) in rejected {
                                finish_entry(&waiter, Err(err));
                            }
                            for waiter in valid_waiters {
                                finish_entry(&waiter, Err(e.clone()));
                            }
                        }
                    }
                }
                _ => {
                    drop(wal_guard);
                    for p in sorted {
                        finish_entry(&p.waiter, Ok(GroupCommitOutcome::NeedsCheckpoint));
                    }
                }
            }
        }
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
            finish_entry(&p.waiter, Err(err.clone()));
        }
        st.leader_active = false;
    }
}

fn finish_entry(entry: &PendingWaiter, res: Result<GroupCommitOutcome>) {
    let mut done = entry.done.lock().unwrap_or_else(|e| e.into_inner());
    *done = Some(res);
    entry.cv.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{Container, CreateOptions, SyncMode};
    use crate::format::consts::{FEATURE_ROW_PLACEMENT, PageKind};
    use crate::format::page::{Page, encode_page};
    use crate::io::{MemVfs, OpenMode, Vfs};
    use crate::wal::{encode_v2_commit_frame, read_valid_frames, wal_path_for, WalCommitFrame, WAL_V2_MIN_RING_BYTES};
    use pgarbor_common::PageId;
    use std::path::Path;
    use std::sync::Arc;

    fn frame(seq: u64, pid: u64, fill: u8) -> Vec<u8> {
        let page = encode_page(
            4096,
            &Page {
                kind: PageKind::Leaf,
                id: PageId(pid),
                commit_seq: CommitSeq(seq),
                payload: vec![fill; 128],
            },
        )
        .unwrap();
        let cf = WalCommitFrame {
            commit_seq: CommitSeq(seq),
            directory_root: PageId(pid),
            page_count: pid,
            feature_flags: FEATURE_ROW_PLACEMENT,
            pages: vec![(PageId(pid), page)],
        };
        encode_v2_commit_frame(&cf, 4096, 1).unwrap()
    }

    fn enqueue(group: &WalGroupCommit, seq: u64, pid: u64, fill: u8) -> Arc<PendingWaiter> {
        let waiter = Arc::new(PendingWaiter {
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        let mut st = group.lock_mu();
        st.queue.push_back(QueuedFrame {
            commit_seq: CommitSeq(seq),
            frame_bytes: frame(seq, pid, fill),
            waiter: Arc::clone(&waiter),
        });
        waiter
    }

    fn take_result(w: &PendingWaiter) -> Result<GroupCommitOutcome> {
        w.done.lock().unwrap().take().expect("waiter must have result")
    }

    #[test]
    fn group_commit_isolates_duplicate_and_stale_frames() {
        let mem = Arc::new(MemVfs::new());
        let db_path = Path::new("/grp_iso.pga");
        let wal_path = wal_path_for(db_path);
        let c = Container::create_with(
            mem.clone(),
            db_path,
            &CreateOptions {
                page_size: 4096,
                sync: SyncMode::Full,
                micro_wal: true,
                wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
                ..Default::default()
            },
        )
        .unwrap();
        let sb = c.superblock();

        // Advance ring to commit_seq 2 first.
        let r0 = WalGroupCommit::submit_for_container(&c.inner, CommitSeq(2), frame(2, 1, 0x22)).unwrap();
        assert_eq!(
            r0,
            GroupCommitOutcome::Appended {
                durable_seq: CommitSeq(2),
                wake_checkpoint: false,
            }
        );

        // Enqueue out-of-order, stale (seq 2), duplicate (seq 3), and valid siblings (seq 3, 4)
        // in one batch and drive the production leader loop deterministically.
        let g = &c.inner.wal_group;
        let w_valid4 = enqueue(g, 4, 3, 0x44);
        let w_valid3 = enqueue(g, 3, 2, 0x33);
        let w_stale2 = enqueue(g, 2, 1, 0xAA);
        let w_dup3 = enqueue(g, 3, 2, 0xBB);
        g.lock_mu().leader_active = true;
        let path = c.inner.path.clone();
        g.run_leader_loop(
            &c.inner.wal,
            &|reason| c.inner.poison(reason),
            &|reason| error::poisoned(&path, reason),
        );

        let err_stale = take_result(&w_stale2).unwrap_err();
        assert!(err_stale.message.contains("must be strictly greater"), "{}", err_stale.message);
        let err_dup = take_result(&w_dup3).unwrap_err();
        assert!(err_dup.message.contains("must be strictly greater"), "{}", err_dup.message);
        assert_eq!(
            take_result(&w_valid3).unwrap(),
            GroupCommitOutcome::Appended {
                durable_seq: CommitSeq(4),
                wake_checkpoint: false,
            }
        );
        assert_eq!(
            take_result(&w_valid4).unwrap(),
            GroupCommitOutcome::Appended {
                durable_seq: CommitSeq(4),
                wake_checkpoint: false,
            }
        );
        assert!(!c.is_poisoned());
        assert_eq!(c.wal_durable_seq(), 4);

        // Only-stale batch must fail cleanly without poisoning.
        let w_only_stale = enqueue(g, 4, 3, 0xCC);
        g.lock_mu().leader_active = true;
        g.run_leader_loop(
            &c.inner.wal,
            &|reason| c.inner.poison(reason),
            &|reason| error::poisoned(&path, reason),
        );
        assert!(take_result(&w_only_stale).unwrap_err().message.contains("must be strictly greater"));
        assert!(!c.is_poisoned());

        let f = mem.open(&wal_path, OpenMode::ReadOnly).unwrap();
        let rep = read_valid_frames(f.as_ref(), &wal_path, &sb, 0).unwrap();
        assert!(!rep.truncated_tail);
        assert_eq!(rep.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![2, 3, 4]);
    }

    #[test]
    fn group_commit_isolates_malformed_frames() {
        let mem = Arc::new(MemVfs::new());
        let db_path = Path::new("/grp_malformed.pga");
        let wal_path = wal_path_for(db_path);
        let c = Container::create_with(
            mem.clone(),
            db_path,
            &CreateOptions {
                page_size: 4096,
                sync: SyncMode::Full,
                micro_wal: true,
                wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
                ..Default::default()
            },
        )
        .unwrap();
        let sb = c.superblock();

        let g = &c.inner.wal_group;
        let w_valid2 = enqueue(g, 2, 1, 0x22);
        let w_unaligned = {
            let waiter = Arc::new(PendingWaiter { done: Mutex::new(None), cv: Condvar::new() });
            g.lock_mu().queue.push_back(QueuedFrame {
                commit_seq: CommitSeq(3),
                frame_bytes: vec![0u8; 100],
                waiter: Arc::clone(&waiter),
            });
            waiter
        };
        let w_bad_hdr = {
            let mut bad = frame(4, 3, 0x44);
            bad[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
            let waiter = Arc::new(PendingWaiter { done: Mutex::new(None), cv: Condvar::new() });
            g.lock_mu().queue.push_back(QueuedFrame {
                commit_seq: CommitSeq(4),
                frame_bytes: bad,
                waiter: Arc::clone(&waiter),
            });
            waiter
        };
        let w_bad_magic = {
            let mut bad = frame(6, 5, 0x66);
            bad[0..4].copy_from_slice(b"NOPE");
            let waiter = Arc::new(PendingWaiter { done: Mutex::new(None), cv: Condvar::new() });
            g.lock_mu().queue.push_back(QueuedFrame {
                commit_seq: CommitSeq(6),
                frame_bytes: bad,
                waiter: Arc::clone(&waiter),
            });
            waiter
        };
        let w_bad_padded = {
            let mut bad = frame(7, 6, 0x77);
            bad[64..72].copy_from_slice(&4096u64.to_le_bytes());
            let waiter = Arc::new(PendingWaiter { done: Mutex::new(None), cv: Condvar::new() });
            g.lock_mu().queue.push_back(QueuedFrame {
                commit_seq: CommitSeq(7),
                frame_bytes: bad,
                waiter: Arc::clone(&waiter),
            });
            waiter
        };
        let w_valid3 = enqueue(g, 3, 2, 0x33);
        let w_valid5 = enqueue(g, 5, 4, 0x55);

        g.lock_mu().leader_active = true;
        let path = c.inner.path.clone();
        g.run_leader_loop(
            &c.inner.wal,
            &|reason| c.inner.poison(reason),
            &|reason| error::poisoned(&path, reason),
        );

        assert!(take_result(&w_unaligned).unwrap_err().message.contains("not a positive multiple"));
        assert!(take_result(&w_bad_hdr).unwrap_err().message.contains("overflow"));
        assert!(take_result(&w_bad_magic).unwrap_err().message.contains("bad magic"));
        assert!(take_result(&w_bad_padded).unwrap_err().message.contains("padded_len"));
        for w in [w_valid2, w_valid3, w_valid5] {
            assert_eq!(
                take_result(&w).unwrap(),
                GroupCommitOutcome::Appended {
                    durable_seq: CommitSeq(5),
                    wake_checkpoint: false,
                }
            );
        }
        assert!(!c.is_poisoned());
        assert_eq!(c.wal_durable_seq(), 5);

        let f = mem.open(&wal_path, OpenMode::ReadOnly).unwrap();
        let rep = read_valid_frames(f.as_ref(), &wal_path, &sb, 0).unwrap();
        assert!(!rep.truncated_tail);
        assert_eq!(rep.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![2, 3, 5]);
    }
}
