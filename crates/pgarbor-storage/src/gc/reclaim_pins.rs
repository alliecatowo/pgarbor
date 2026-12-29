//! Threshold helpers, disk-reserve checks, and root-carrying pin tables for online reclaim.
use super::{
    DEFAULT_RESERVE_PAGES, DISK_WARN_HARD_PCT, DISK_WARN_SOFT_PCT, RECLAIM_MIN_GARBAGE_BYTES,
};
use pgarbor_common::{CommitSeq, PageId, PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Garbage threshold for starting a reclaim pass: `max(256 MiB, reachable_bytes / 2)`.
pub fn reclaim_garbage_threshold(reachable_bytes: u64) -> u64 {
    RECLAIM_MIN_GARBAGE_BYTES.max(reachable_bytes / 2)
}

/// Whether a writable open must run a full verification because the file's `(dev, ino)` identity
/// changed since the last recorded open (for example after a live `cp`).
pub fn check_file_identity_change(recorded: Option<(u64, u64)>, current: Option<(u64, u64)>) -> bool {
    match (recorded, current) {
        (Some(prev), Some(now)) => prev != now,
        _ => false,
    }
}

/// Emit a warning when usage reaches 80% or 90% of `limit_bytes`.
pub fn disk_usage_warning(used_bytes: u64, limit_bytes: u64, label: &str) -> Option<String> {
    if limit_bytes == 0 {
        return None;
    }
    let pct = (u128::from(used_bytes).saturating_mul(100) / u128::from(limit_bytes)) as u64;
    if pct >= u64::from(DISK_WARN_HARD_PCT) {
        Some(format!("{label} usage is at {pct}% ({used_bytes} / {limit_bytes} bytes); urgent limit ({DISK_WARN_HARD_PCT}%) reached"))
    } else if pct >= u64::from(DISK_WARN_SOFT_PCT) {
        Some(format!("{label} usage is at {pct}% ({used_bytes} / {limit_bytes} bytes); warning threshold ({DISK_WARN_SOFT_PCT}%) reached"))
    } else {
        None
    }
}

/// Warn when the apparent file length reaches one quarter of the filesystem limit; `compact`
/// resets the apparent size.
pub fn apparent_size_warning(apparent_bytes: u64, max_file_bytes: u64) -> Option<String> {
    if max_file_bytes == 0 {
        return None;
    }
    let threshold = max_file_bytes / 4;
    if apparent_bytes >= threshold {
        Some(format!(
            "apparent file size ({apparent_bytes} bytes) has reached at least 25% of the {max_file_bytes}-byte limit; run compact to reset it"
        ))
    } else {
        None
    }
}

/// Purpose of a storage write when checking the full-disk reserve (A4/C7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritePurpose {
    /// Regular DML/DDL/checkpoint write; refused once free space falls into the reserve.
    Normal,
    /// History trim commit; permitted to consume the reserve so space can be freed.
    HistoryTrim,
    /// `DROP` or `TRUNCATE`; permitted to consume the reserve so space can be freed.
    DropOrTruncate,
}

/// Full-disk reserve configuration so history trim commits, `DROP`, and `TRUNCATE` still run
/// when the disk hits full (A4/C7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReserve {
    pub reserve_pages: u64,
}

impl Default for DiskReserve {
    fn default() -> Self {
        Self { reserve_pages: DEFAULT_RESERVE_PAGES }
    }
}

impl DiskReserve {
    pub fn reserve_bytes(&self, page_size: u32) -> u64 {
        self.reserve_pages.saturating_mul(u64::from(page_size))
    }

    /// Check whether a write of `purpose` is allowed given `free_bytes` on the target filesystem.
    pub fn allow_write(&self, free_bytes: u64, page_size: u32, purpose: WritePurpose) -> Result<()> {
        match purpose {
            WritePurpose::HistoryTrim | WritePurpose::DropOrTruncate => Ok(()),
            WritePurpose::Normal => {
                let reserved = self.reserve_bytes(page_size);
                if free_bytes <= reserved {
                    Err(PgError::new(
                        SqlState::DISK_FULL,
                        format!(
                            "insufficient free disk space: {free_bytes} bytes available, {reserved} bytes reserved for history trim, DROP, and TRUNCATE"
                        ),
                    )
                    .with_hint("Check free disk space, run history purge/reclaim, or drop unused data."))
                } else {
                    Ok(())
                }
            }
        }
    }
}

/// One active pin carrying `PageId` roots (not just a `CommitSeq`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedRoots {
    pub id: u64,
    pub commit_seq: CommitSeq,
    pub directory_root: PageId,
    pub roots: Vec<PageId>,
    pub file_identity: Option<(u64, u64)>,
}

#[derive(Debug, Default)]
struct RootPinInner {
    next_id: AtomicU64,
    entries: Mutex<BTreeMap<u64, PinnedRoots>>,
}

/// Process-local pin table whose entries carry `PageId` roots (C1).
#[derive(Clone, Debug, Default)]
pub struct RootPinTable {
    inner: Arc<RootPinInner>,
}

/// Releases its root pin on drop.
#[derive(Debug)]
pub struct RootPinGuard {
    inner: Arc<RootPinInner>,
    id: u64,
    commit_seq: CommitSeq,
    directory_root: PageId,
    roots: Vec<PageId>,
}

impl RootPinGuard {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn commit_seq(&self) -> CommitSeq {
        self.commit_seq
    }
    pub fn directory_root(&self) -> PageId {
        self.directory_root
    }
    pub fn roots(&self) -> &[PageId] {
        &self.roots
    }
}

impl Drop for RootPinGuard {
    fn drop(&mut self) {
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(&self.id);
    }
}

impl RootPinTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin `commit_seq`, `directory_root`, and any explicit data/history `PageId` roots.
    /// `PageId::NONE` entries are dropped and duplicates are removed.
    pub fn pin_roots(
        &self,
        commit_seq: CommitSeq,
        directory_root: PageId,
        roots: Vec<PageId>,
        file_identity: Option<(u64, u64)>,
    ) -> RootPinGuard {
        let mut dedup = BTreeSet::new();
        let cleaned: Vec<PageId> = roots
            .into_iter()
            .filter(|r| !r.is_none() && dedup.insert(*r))
            .collect();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let record = PinnedRoots {
            id,
            commit_seq,
            directory_root,
            roots: cleaned.clone(),
            file_identity,
        };
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(id, record);
        RootPinGuard {
            inner: self.inner.clone(),
            id,
            commit_seq,
            directory_root,
            roots: cleaned,
        }
    }

    /// Total number of active root pins.
    pub fn active(&self) -> usize {
        self.inner.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Oldest pinned commit sequence, if any pin is active.
    pub fn oldest_commit(&self) -> Option<CommitSeq> {
        let entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.values().map(|p| p.commit_seq).min()
    }

    /// Snapshot of all active pins.
    pub fn snapshot_pins(&self) -> Vec<PinnedRoots> {
        let entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.values().cloned().collect()
    }
}
