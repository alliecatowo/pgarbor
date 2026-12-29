//! `synchronous_commit=off` durability mode (`S1`, `docs/design/next-generation.md` §5).
//!
//! # Crash-safety guarantee
//! PGArbor uses dual superblock slots and append-only copy-on-write pages. Simply skipping both
//! `sync_data` barriers on every commit (raw `SyncMode::Off`) would let an OS reorder a superblock
//! write ahead of its referenced pages, corrupting the container on power cut.
//!
//! Instead, `synchronous_commit = off` uses [`DeferredDurability`]:
//! 1. Each commit writes its new pages past `page_count` (never touching pages reachable from
//!    either superblock slot) and advances the in-memory `acked_seq` WITHOUT running `sync_data`
//!    and WITHOUT overwriting either superblock slot.
//! 2. Readers in the same process immediately see `acked_seq` through the published snapshot.
//! 3. When [`DeferredDurability::flush_durable`] runs (periodic flush, checkpoint, clean close,
//!    or the next `synchronous_commit = on | local | remote_write | remote_apply` commit), it runs
//!    the strict atomic barrier:
//!    `sync_data` (all pages up to `target_seq`) -> write inactive superblock slot -> `sync_data`.
//! 4. On a power cut at ANY point, disk holds only superblocks whose pages were already synced.
//!    Recent un-flushed commits in `(durable_seq, acked_seq]` may be lost (matching PostgreSQL
//!    18.7 `synchronous_commit = off`), and the container is NEVER corrupted.
//!
//! # `wal_sync_method` policy
//! Per `docs/design/next-generation.md` §5, valid PostgreSQL `wal_sync_method` values
//! (`fsync`, `fdatasync`, `open_sync`, `open_datasync`) are accepted for compatibility and NEVER
//! weaken the container's flush strength. Attempts to weaken flushes via `wal_sync_method` are
//! explicitly rejected.

use pgarbor_common::{CommitSeq, PgError, Result, SqlState};
use pgarbor_storage::FileIo;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// PostgreSQL 18.7 `synchronous_commit` enum values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SynchronousCommit {
    #[default]
    On,
    Off,
    Local,
    RemoteWrite,
    RemoteApply,
}

impl SynchronousCommit {
    /// Parse a PostgreSQL `synchronous_commit` setting string (case-insensitive, matching PG).
    pub fn parse(raw: &str) -> Result<SynchronousCommit> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "on" | "true" | "yes" | "1" => Ok(SynchronousCommit::On),
            "off" | "false" | "no" | "0" => Ok(SynchronousCommit::Off),
            "local" => Ok(SynchronousCommit::Local),
            "remote_write" => Ok(SynchronousCommit::RemoteWrite),
            "remote_apply" => Ok(SynchronousCommit::RemoteApply),
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"synchronous_commit\": \"{raw}\""),
            )
            .with_hint("Available values: local, remote_write, remote_apply, on, off.")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SynchronousCommit::On => "on",
            SynchronousCommit::Off => "off",
            SynchronousCommit::Local => "local",
            SynchronousCommit::RemoteWrite => "remote_write",
            SynchronousCommit::RemoteApply => "remote_apply",
        }
    }

    /// Returns `true` when this commit must wait for durable disk flush before returning `Ok`.
    pub fn requires_sync_on_commit(self) -> bool {
        !matches!(self, SynchronousCommit::Off)
    }
}

/// Validated PostgreSQL `wal_sync_method` values. All keep full disk flush strength.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalSyncMethod {
    Fsync,
    Fdatasync,
    OpenSync,
    OpenDatasync,
}

/// Outcome of validating a `wal_sync_method` setting change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalSyncMethodDecision {
    pub method: WalSyncMethod,
    /// Always `true`: `wal_sync_method` never weakens PGArbor's flush barrier.
    pub keeps_full_sync: bool,
}

/// Validate a `wal_sync_method` value without weakening durability.
pub fn validate_wal_sync_method(raw: &str) -> Result<WalSyncMethodDecision> {
    let lower = raw.trim().to_ascii_lowercase();
    let method = match lower.as_str() {
        "fsync" => WalSyncMethod::Fsync,
        "fdatasync" => WalSyncMethod::Fdatasync,
        "open_sync" => WalSyncMethod::OpenSync,
        "open_datasync" => WalSyncMethod::OpenDatasync,
        _ => {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"wal_sync_method\": \"{raw}\""),
            )
            .with_hint("Available values: fsync, fdatasync, open_sync, open_datasync."));
        }
    };
    Ok(WalSyncMethodDecision { method, keeps_full_sync: true })
}

/// Reject any attempt to weaken the container flush barrier through `wal_sync_method`.
pub fn reject_wal_sync_method_weakening(raw: &str, weaken_requested: bool) -> Result<WalSyncMethodDecision> {
    if weaken_requested {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot weaken flush durability through \"wal_sync_method\" (\"{raw}\")"),
        )
        .with_hint("Use synchronous_commit = off to defer commit fsync without risking corruption."));
    }
    validate_wal_sync_method(raw)
}

/// Per-commit durability plan derived from `synchronous_commit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitSyncPlan {
    /// Whether this commit must run `sync_data` on pages before writing the superblock slot.
    pub sync_pages_now: bool,
    /// Whether this commit must write the superblock slot immediately (always false while deferred
    /// with unsynced pages so power cut can never expose a superblock pointing at unsynced pages).
    pub write_superblock_now: bool,
    /// Whether this commit must run `sync_data` after writing the superblock slot.
    pub sync_superblock_now: bool,
    /// Whether the caller may acknowledge `COMMIT` while leaving `durable_seq < acked_seq`.
    pub defer_superblock: bool,
}

impl CommitSyncPlan {
    /// Compute the exact safe commit plan for `mode`.
    pub fn for_mode(mode: SynchronousCommit) -> CommitSyncPlan {
        if mode.requires_sync_on_commit() {
            CommitSyncPlan {
                sync_pages_now: true,
                write_superblock_now: true,
                sync_superblock_now: true,
                defer_superblock: false,
            }
        } else {
            CommitSyncPlan {
                sync_pages_now: false,
                write_superblock_now: false,
                sync_superblock_now: false,
                defer_superblock: true,
            }
        }
    }
}

/// Pending superblock image awaiting the atomic page-sync -> superblock-write -> superblock-sync
/// barrier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSuperblock {
    pub commit_seq: CommitSeq,
    pub slot: usize,
    pub image: Vec<u8>,
}

/// Counters exposing how many commits bypassed per-commit fsyncs versus how many barrier flushes
/// occurred (used by tests and benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DurabilityStats {
    pub synced_commits: u64,
    pub deferred_commits: u64,
    pub barrier_flushes: u64,
    pub fsync_calls: u64,
    pub acked_seq: u64,
    pub durable_seq: u64,
}

/// Tracks acknowledged vs durable commits for power-cut-safe `synchronous_commit = off`.
///
/// The invariant `durable_seq <= acked_seq` always holds. While `durable_seq < acked_seq`, only
/// new pages past the last durable `page_count` have been written to disk; the inactive superblock
/// slot is NOT written until `sync_data` makes those pages durable first.
#[derive(Debug)]
pub struct DeferredDurability {
    flush_mu: Mutex<()>,
    acked_seq: AtomicU64,
    durable_seq: AtomicU64,
    synced_commits: AtomicU64,
    deferred_commits: AtomicU64,
    barrier_flushes: AtomicU64,
    fsync_calls: AtomicU64,
    poisoned: AtomicBool,
}

impl DeferredDurability {
    pub fn new(initial_durable: CommitSeq) -> DeferredDurability {
        DeferredDurability {
            flush_mu: Mutex::new(()),
            acked_seq: AtomicU64::new(initial_durable.0),
            durable_seq: AtomicU64::new(initial_durable.0),
            synced_commits: AtomicU64::new(0),
            deferred_commits: AtomicU64::new(0),
            barrier_flushes: AtomicU64::new(0),
            fsync_calls: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        }
    }

    pub fn stats(&self) -> DurabilityStats {
        DurabilityStats {
            synced_commits: self.synced_commits.load(Ordering::Acquire),
            deferred_commits: self.deferred_commits.load(Ordering::Acquire),
            barrier_flushes: self.barrier_flushes.load(Ordering::Acquire),
            fsync_calls: self.fsync_calls.load(Ordering::Acquire),
            acked_seq: self.acked_seq.load(Ordering::Acquire),
            durable_seq: self.durable_seq.load(Ordering::Acquire),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.durable_seq.load(Ordering::Acquire) < self.acked_seq.load(Ordering::Acquire)
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// Record a commit that took the `synchronous_commit = off` fast path (0 fsyncs, superblock
    /// deferred until the next durability barrier).
    pub fn record_deferred_commit(&self, seq: CommitSeq) {
        let _ = self.acked_seq.fetch_max(seq.0, Ordering::AcqRel);
        self.deferred_commits.fetch_add(1, Ordering::Relaxed);
    }

    /// Commit `pending` durably to `file` with strict atomic ordering:
    /// `sync_data(pages)` -> `write_at(slot_offset, image)` -> `sync_data(superblock)`.
    ///
    /// A failed `sync_data` or superblock write poisons this tracker (mirroring `WriteTxn`).
    /// Safe to call both for a single `synchronous_commit = on` commit and to flush a batch of
    /// earlier `synchronous_commit = off` commits in ONE barrier (2 fsyncs total for the batch).
    pub fn flush_pending(
        &self,
        file: &dyn FileIo,
        slot_size: u64,
        pending: &PendingSuperblock,
        from_sync_commit: bool,
    ) -> Result<()> {
        let _guard = self.flush_mu.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_poisoned() {
            return Err(PgError::new(
                SqlState::IO_ERROR,
                "durability barrier unavailable after an earlier I/O failure",
            ));
        }
        if pending.slot >= 2 || slot_size == 0 || pending.image.len() as u64 != slot_size {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid superblock slot {} or image size {} (expected {slot_size})", pending.slot, pending.image.len()),
            ));
        }
        let offset = (pending.slot as u64)
            .checked_mul(slot_size)
            .ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, "superblock slot offset overflow"))?;
        // Step 1: order every page referenced by `pending` strictly BEFORE touching either
        // superblock (Apple `F_BARRIERFSYNC`, `sync_data()` elsewhere), then run full `sync_data()`
        // in Step 3 after writing the superblock slot.
        if let Err(e) = file.sync_barrier() {
            self.poisoned.store(true, Ordering::Release);
            return Err(PgError::new(SqlState::IO_ERROR, format!("fsync before superblock failed: {e}")));
        }
        self.fsync_calls.fetch_add(1, Ordering::Relaxed);

        // Step 2: write the inactive superblock slot (never overwriting the last durable slot).
        if let Err(e) = file.write_all_at(offset, &pending.image) {
            self.poisoned.store(true, Ordering::Release);
            return Err(PgError::new(SqlState::IO_ERROR, format!("superblock write failed: {e}")));
        }

        // Step 3: persist the new superblock slot before advancing `durable_seq`.
        if let Err(e) = file.sync_data() {
            self.poisoned.store(true, Ordering::Release);
            return Err(PgError::new(SqlState::IO_ERROR, format!("fsync after superblock failed: {e}")));
        }
        self.fsync_calls.fetch_add(1, Ordering::Relaxed);
        self.barrier_flushes.fetch_add(1, Ordering::Relaxed);

        let _ = self.acked_seq.fetch_max(pending.commit_seq.0, Ordering::AcqRel);
        let _ = self.durable_seq.fetch_max(pending.commit_seq.0, Ordering::AcqRel);
        if from_sync_commit {
            self.synced_commits.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_storage::{
        format::consts::{DEFAULT_PAGE_SIZE, PageKind, SUPERBLOCK_SLOT_SIZE},
        format::page::{encode_page, Page},
        format::superblock::{choose_slot, Superblock},
        LockMode, OpenOptions,
    };
    use pgarbor_common::{DatabaseUuid, PageId};
    use std::io;
    use std::sync::{Arc, Mutex};

    /// Simulated disk separating durable bytes (persisted by `sync_data`) from buffered OS writes.
    /// A simulated power cut discards ALL buffered writes (or any arbitrary subset) to prove the
    /// container on disk always recovers cleanly without corruption.
    #[derive(Clone, Default)]
    struct PowerCutFile {
        inner: Arc<Mutex<PowerCutState>>,
    }

    impl std::fmt::Debug for PowerCutFile {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("PowerCutFile")
        }
    }

    #[derive(Default)]
    struct PowerCutState {
        durable: Vec<u8>,
        buffered: Vec<(u64, Vec<u8>)>,
        syncs: u64,
    }

    impl PowerCutFile {
        fn with_initial(bytes: Vec<u8>) -> PowerCutFile {
            PowerCutFile {
                inner: Arc::new(Mutex::new(PowerCutState {
                    durable: bytes,
                    buffered: Vec::new(),
                    syncs: 0,
                })),
            }
        }

        fn durable_snapshot(&self) -> Vec<u8> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).durable.clone()
        }

        /// Simulate power cut keeping only the first `keep` buffered writes (reordered arbitrarily
        /// from the end to model OS write reordering before fsync).
        fn crash_keeping_reversed(&self, keep: usize) -> Vec<u8> {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut img = st.durable.clone();
            for (off, data) in st.buffered.iter().rev().take(keep) {
                let end = (*off as usize).saturating_add(data.len());
                if end > img.len() {
                    img.resize(end, 0);
                }
                img[*off as usize..end].copy_from_slice(data);
            }
            img
        }
    }

    impl FileIo for PowerCutFile {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut img = st.durable.clone();
            for (off, data) in &st.buffered {
                let end = (*off as usize).saturating_add(data.len());
                if end > img.len() {
                    img.resize(end, 0);
                }
                img[*off as usize..end].copy_from_slice(data);
            }
            let start = offset as usize;
            if start >= img.len() {
                return Ok(0);
            }
            let n = buf.len().min(img.len() - start);
            buf[..n].copy_from_slice(&img[start..start + n]);
            Ok(n)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.buffered.push((offset, buf.to_vec()));
            Ok(buf.len())
        }
        fn sync_data(&self) -> io::Result<()> {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let pending = std::mem::take(&mut st.buffered);
            for (off, data) in pending {
                let end = (off as usize).saturating_add(data.len());
                if end > st.durable.len() {
                    st.durable.resize(end, 0);
                }
                st.durable[off as usize..end].copy_from_slice(&data);
            }
            st.syncs += 1;
            Ok(())
        }
        fn sync_all(&self) -> io::Result<()> {
            self.sync_data()
        }
        fn len(&self) -> io::Result<u64> {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut max_len = st.durable.len() as u64;
            for (off, data) in &st.buffered {
                max_len = max_len.max(off.saturating_add(data.len() as u64));
            }
            Ok(max_len)
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.durable.resize(len as usize, 0);
            st.buffered.clear();
            Ok(())
        }
        fn try_lock(&self, _mode: LockMode) -> io::Result<()> {
            Ok(())
        }
        fn unlock(&self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn parse_and_reject_wal_sync_method_weakening() {
        assert_eq!(SynchronousCommit::parse("off").unwrap(), SynchronousCommit::Off);
        assert_eq!(SynchronousCommit::parse("ON").unwrap(), SynchronousCommit::On);
        assert_eq!(SynchronousCommit::parse("local").unwrap(), SynchronousCommit::Local);
        assert_eq!(SynchronousCommit::parse("remote_write").unwrap(), SynchronousCommit::RemoteWrite);
        assert_eq!(SynchronousCommit::parse("remote_apply").unwrap(), SynchronousCommit::RemoteApply);
        assert_eq!(SynchronousCommit::parse("bogus").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);

        assert!(!CommitSyncPlan::for_mode(SynchronousCommit::Off).write_superblock_now);
        assert!(CommitSyncPlan::for_mode(SynchronousCommit::On).sync_pages_now);

        for m in ["fsync", "fdatasync", "open_sync", "open_datasync"] {
            assert!(validate_wal_sync_method(m).unwrap().keeps_full_sync);
        }
        assert_eq!(
            reject_wal_sync_method_weakening("fdatasync", true).unwrap_err().sqlstate,
            SqlState::FEATURE_NOT_SUPPORTED
        );
        assert_eq!(
            validate_wal_sync_method("none").unwrap_err().sqlstate,
            SqlState::INVALID_PARAMETER_VALUE
        );
        let _ = OpenOptions::default();
    }

    #[test]
    fn sync_commit_off_power_cut_never_corrupts_file() {
        let ps = DEFAULT_PAGE_SIZE;
        let uuid = DatabaseUuid([7u8; 16]);
        let sb0 = Superblock::new_empty(ps, uuid, 1);
        let mut init = vec![0u8; 2 * SUPERBLOCK_SLOT_SIZE];
        init[..SUPERBLOCK_SLOT_SIZE].copy_from_slice(&sb0.encode().unwrap());
        let file = PowerCutFile::with_initial(init);
        let dur = DeferredDurability::new(CommitSeq(1));

        // Execute 50 deferred commits (0 per-commit fsyncs, superblock untouched!).
        let mut latest_sb = sb0;
        for seq in 2u64..=51 {
            let page_id = PageId(seq - 1);
            let payload = vec![seq as u8; 16];
            let encoded = encode_page(ps, &Page { id: page_id, kind: PageKind::Leaf, commit_seq: CommitSeq(seq), payload }).unwrap();
            let off = 2 * SUPERBLOCK_SLOT_SIZE as u64 + (page_id.0 - 1) * ps as u64;
            file.write_at(off, &encoded).unwrap();
            latest_sb = Superblock {
                commit_seq: CommitSeq(seq),
                page_count: page_id.0,
                ..sb0
            };
            dur.record_deferred_commit(CommitSeq(seq));
        }
        assert_eq!(dur.stats().fsync_calls, 0);
        assert_eq!(dur.stats().deferred_commits, 50);
        assert!(dur.has_pending());

        // Power cut with ANY subset of buffered page writes (even reversed!): disk ALWAYS recovers
        // cleanly at durable commit 1 with zero corruption.
        for keep in [0usize, 1, 17, 50] {
            let crashed = file.crash_keeping_reversed(keep);
            let slots = [
                Superblock::decode(&crashed[..SUPERBLOCK_SLOT_SIZE]).unwrap(),
                Superblock::decode(&crashed[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]).unwrap(),
            ];
            let chosen = choose_slot(std::path::Path::new("crash.pga"), &slots).unwrap();
            assert_eq!(chosen.superblock.commit_seq, CommitSeq(1));
            assert_eq!(chosen.superblock.page_count, 0);
        }

        // Now flush once (2 fsyncs total for all 50 commits!): all 50 commits become durable.
        let pending = PendingSuperblock {
            commit_seq: latest_sb.commit_seq,
            slot: 1,
            image: latest_sb.encode().unwrap(),
        };
        dur.flush_pending(&file, SUPERBLOCK_SLOT_SIZE as u64, &pending, false).unwrap();
        assert_eq!(dur.stats().fsync_calls, 2);
        assert_eq!(dur.stats().durable_seq, 51);
        assert!(!dur.has_pending());

        let disk = file.durable_snapshot();
        let slots = [
            Superblock::decode(&disk[..SUPERBLOCK_SLOT_SIZE]).unwrap(),
            Superblock::decode(&disk[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]).unwrap(),
        ];
        let chosen = choose_slot(std::path::Path::new("ok.pga"), &slots).unwrap();
        assert_eq!(chosen.superblock.commit_seq, CommitSeq(51));
        assert_eq!(chosen.superblock.page_count, 50);
    }

    #[derive(Debug)]
    struct ShortWriteFile {
        inner: PowerCutFile,
        max_chunk: usize,
        zero_after: Option<usize>,
        calls: Mutex<usize>,
    }

    impl FileIo for ShortWriteFile {
        fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> { self.inner.read_at(o, b) }
        fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> {
            let mut n = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            if self.zero_after.is_some_and(|limit| *n >= limit) {
                return Ok(0);
            }
            *n += 1;
            let take = b.len().min(self.max_chunk);
            self.inner.write_at(o, &b[..take])
        }
        fn sync_data(&self) -> io::Result<()> { self.inner.sync_data() }
        fn sync_all(&self) -> io::Result<()> { self.inner.sync_all() }
        fn len(&self) -> io::Result<u64> { self.inner.len() }
        fn set_len(&self, l: u64) -> io::Result<()> { self.inner.set_len(l) }
        fn try_lock(&self, m: LockMode) -> io::Result<()> { self.inner.try_lock(m) }
        fn unlock(&self) -> io::Result<()> { self.inner.unlock() }
    }

    #[test]
    fn flush_pending_handles_short_writes_and_write_zero() {
        let ps = DEFAULT_PAGE_SIZE;
        let sb0 = Superblock::new_empty(ps, DatabaseUuid([9u8; 16]), 1);
        let mut init = vec![0u8; 2 * SUPERBLOCK_SLOT_SIZE];
        init[..SUPERBLOCK_SLOT_SIZE].copy_from_slice(&sb0.encode().unwrap());
        let sb1 = Superblock { commit_seq: CommitSeq(2), ..sb0 };
        let pending = PendingSuperblock { commit_seq: CommitSeq(2), slot: 1, image: sb1.encode().unwrap() };

        // Case 1: repeated short writes loop to completion via write_all_at.
        let inner = PowerCutFile::with_initial(init.clone());
        let partial = ShortWriteFile { inner: inner.clone(), max_chunk: 1000, zero_after: None, calls: Mutex::new(0) };
        let dur = DeferredDurability::new(CommitSeq(1));
        dur.flush_pending(&partial, SUPERBLOCK_SLOT_SIZE as u64, &pending, true).unwrap();
        assert!(!dur.is_poisoned());
        assert_eq!(dur.stats().durable_seq, 2);
        let disk = inner.durable_snapshot();
        assert_eq!(&disk[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE], pending.image.as_slice());

        // Case 2: short write followed by Ok(0) (WriteZero) fails, poisons, and does not advance durable_seq.
        let inner2 = PowerCutFile::with_initial(init);
        let stalled = ShortWriteFile { inner: inner2, max_chunk: 1000, zero_after: Some(1), calls: Mutex::new(0) };
        let dur2 = DeferredDurability::new(CommitSeq(1));
        let err = dur2.flush_pending(&stalled, SUPERBLOCK_SLOT_SIZE as u64, &pending, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::IO_ERROR);
        assert!(dur2.is_poisoned());
        assert_eq!(dur2.stats().durable_seq, 1);
    }

    #[test]
    fn flush_pending_rejects_bad_slot_and_size_without_poisoning() {
        let file = PowerCutFile::with_initial(vec![0u8; 2 * SUPERBLOCK_SLOT_SIZE]);
        let dur = DeferredDurability::new(CommitSeq(1));
        let bad_slot = PendingSuperblock { commit_seq: CommitSeq(2), slot: 2, image: vec![0u8; SUPERBLOCK_SLOT_SIZE] };
        assert_eq!(dur.flush_pending(&file, SUPERBLOCK_SLOT_SIZE as u64, &bad_slot, true).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let bad_len = PendingSuperblock { commit_seq: CommitSeq(2), slot: 1, image: vec![0u8; 16] };
        assert_eq!(dur.flush_pending(&file, SUPERBLOCK_SLOT_SIZE as u64, &bad_len, true).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(dur.flush_pending(&file, 0, &bad_len, true).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(!dur.is_poisoned());
    }
}
