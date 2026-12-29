//! Online mark-and-sweep space reclamation with grace period, hole punching, full-disk reserve,
//! and atomic root-carrying pins (`docs/design/next-generation.md` §2, C1/C5/C6/C7/A4/A6).
//!
//! Safety invariant:
//! 1. Page ids are never reused (`freelist_root` is always 0).
//! 2. Read-and-pin captures `(snapshot, directory_root, explicit_roots)` under the same lock
//!    ([`ReclaimCoordinator::gate`]) that reclaim holds when taking snapshot `S` and collecting
//!    all active pins, closing the two-step read-then-pin race.
//! 3. Mark traces both superblock slots, `S`'s directory tree through [`RootResolver`] (heads,
//!    history entries, fork points, named snapshots, retained deleted branches), and every pinned
//!    `PageId` root matching the current file identity.
//! 4. Unmarked ids in `1..=S.page_count` are candidates. They stay in memory only (after a
//!    restart they are rediscovered and wait again) and are punched only after the 10-minute
//!    grace period (`RECLAIM_GRACE_US`) elapses, while file identity and page generation still
//!    match and `FEATURE_HISTORY_RECLAIM` is durably set in the superblock.
//! 5. Compaction and reclaim exclude each other via [`ReclaimCoordinator::maintenance`].
use crate::container::handle::Container;
use crate::container::options::VerifyLevel;
use crate::container::recovery::read_slots;
use crate::container::snapshot::Snapshot;
use crate::doctor::verify::verify_snapshot;
use crate::error;
use crate::format::consts::{page_offset, FEATURE_HISTORY_RECLAIM};
use crate::format::superblock::SlotStatus;
use crate::gc::trace::{collect_roots, trace, ReachSet};
use crate::io::{sibling_path, OpenMode};
use crate::pager::PageSource;
use crate::roots::{NamedRoot, RootResolver};
use pgarbor_common::time::Instant;
use pgarbor_common::{CommitSeq, PageId, PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Default `pgarbor.history_window`: 24 hours in microseconds.
pub const DEFAULT_HISTORY_WINDOW_US: u64 = 24 * 60 * 60 * 1_000_000;
/// Default `pgarbor.history_size`: 1 GiB.
pub const DEFAULT_HISTORY_SIZE_BYTES: u64 = 1024 * 1024 * 1024;
/// Strict floor: the last 10 minutes are never trimmed by size or disk pressure.
pub const HISTORY_FLOOR_US: u64 = 10 * 60 * 1_000_000;
/// Strict grace period before unmarked candidate pages may be hole-punched (10 minutes).
pub const RECLAIM_GRACE_US: u64 = 10 * 60 * 1_000_000;
/// Minimum garbage bytes before scheduling a reclaim pass: `max(256 MiB, reachable / 2)`.
pub const RECLAIM_MIN_GARBAGE_BYTES: u64 = 256 * 1024 * 1024;
/// Assumed filesystem max file size (ext4 16 TiB) for apparent-size warnings.
pub const EXT4_ASSUMED_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024 * 1024;
/// Default page reserve kept free for history trim commits, `DROP`, and `TRUNCATE`.
pub const DEFAULT_RESERVE_PAGES: u64 = 256;
/// Soft warning threshold (percent of cap or disk).
pub const DISK_WARN_SOFT_PCT: u8 = 80;
/// Hard warning threshold (percent of cap or disk).
pub const DISK_WARN_HARD_PCT: u8 = 90;
/// Suffix used when safely probing hole-punch support on a temporary sibling file.
pub const PUNCH_PROBE_SUFFIX: &str = ".punch-probe-tmp";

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

/// Whether reclaim runs report-only (verifying candidates against `doctor`) or actually punches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimMode {
    /// Default safety mode: mark and compare against `doctor`, never punch holes.
    #[default]
    ReportOnly,
    /// Punch unmarked candidates after the grace period elapses.
    Punch,
}

/// Configuration for a reclaim pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimConfig {
    pub mode: ReclaimMode,
    /// Grace period in microseconds. Clamped to at least [`RECLAIM_GRACE_US`] (10 minutes).
    pub grace_us: u64,
    /// Assumed filesystem max file size for apparent-size warnings.
    pub max_file_bytes: u64,
    /// Page generation recorded in directory metadata (`Mfile_identity`), bumped on compact.
    pub page_generation: u64,
}

impl Default for ReclaimConfig {
    fn default() -> Self {
        Self {
            mode: ReclaimMode::ReportOnly,
            grace_us: RECLAIM_GRACE_US,
            max_file_bytes: EXT4_ASSUMED_MAX_FILE_BYTES,
            page_generation: 0,
        }
    }
}

impl ReclaimConfig {
    /// Effective grace period, strictly enforcing the 10-minute floor.
    pub fn effective_grace_us(&self) -> u64 {
        self.grace_us.max(RECLAIM_GRACE_US)
    }
}

/// In-memory candidate set produced by [`reclaim_mark`].
/// Never persisted: after a restart, candidates are rediscovered and wait the full grace again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateSet {
    pub captured_at_us: u64,
    pub captured_at_mono: Instant,
    pub commit_seq: CommitSeq,
    pub page_count: u64,
    pub page_size: u32,
    pub reachable_pages: u64,
    pub file_identity: Option<(u64, u64)>,
    pub page_generation: u64,
    pub candidates: Vec<PageId>,
}

/// Comparison of reclaim candidates against `doctor` (C5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorComparison {
    pub doctor_unreachable: u64,
    pub candidate_count: u64,
    /// Pages reclaim would treat as candidates that `doctor` marks reachable (MUST be empty).
    pub false_candidates: Vec<PageId>,
    /// Pages `doctor` treats as unreachable that reclaim safely kept (e.g. pinned roots or the
    /// inactive superblock slot).
    pub only_in_doctor: Vec<PageId>,
    pub agrees: bool,
}

/// Result of a reclaim mark/report/punch pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReclaimReport {
    pub mode: ReclaimMode,
    pub commit_seq: CommitSeq,
    pub page_count: u64,
    pub reachable_pages: u64,
    pub candidate_pages: u64,
    pub punched_pages: u64,
    pub punched_bytes: u64,
    pub grace_remaining_us: u64,
    pub punch_supported: bool,
    pub skipped_reason: Option<String>,
    pub doctor_comparison: Option<DoctorComparison>,
    pub apparent_size_bytes: u64,
    pub apparent_size_warning: Option<String>,
}

#[derive(Debug, Default)]
struct ReclaimState {
    candidates: Option<CandidateSet>,
}

/// Coordinates atomic read-and-pin, root-carrying pins, in-memory reclaim candidates, and mutual
/// exclusion between `compact` and `reclaim`.
#[derive(Clone, Debug, Default)]
pub struct ReclaimCoordinator {
    /// Held briefly during (a) read-and-pin and (b) reclaim snapshot + pin-list capture.
    gate: Arc<Mutex<()>>,
    /// Mutual exclusion between `compact` and `reclaim` (mark and punch phases).
    maintenance: Arc<Mutex<()>>,
    pins: RootPinTable,
    state: Arc<Mutex<ReclaimState>>,
}

impl ReclaimCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pins(&self) -> &RootPinTable {
        &self.pins
    }

    /// Acquire the maintenance lock exclusively (used by `compact` to exclude `reclaim`).
    pub fn lock_maintenance(&self) -> MutexGuard<'_, ()> {
        self.maintenance.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Try to acquire the maintenance lock without blocking (used by `reclaim` so it yields if
    /// `compact` is currently running).
    pub fn try_lock_maintenance(&self) -> Option<MutexGuard<'_, ()>> {
        self.maintenance.try_lock().ok()
    }

    /// Atomically snapshot `container`, run `extract(&snap)` to collect the `PageId` roots the
    /// caller will read, and register the [`RootPinGuard`] — all under [`Self::gate`].
    ///
    /// This eliminates the two-step read-then-pin race: reclaim cannot capture snapshot `S` and
    /// inspect `pins` between reading `snap` and recording its `PageId` roots.
    pub fn read_and_pin<T>(
        &self,
        container: &Container,
        extract: impl FnOnce(&Snapshot) -> Result<(Vec<PageId>, T)>,
    ) -> Result<(Snapshot, RootPinGuard, T)> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let snap = container.snapshot();
        let file_identity = snap.pager().file().identity().ok();
        let (roots, value) = extract(&snap)?;
        let guard = self.pins.pin_roots(
            snap.commit_seq(),
            snap.directory_root(),
            roots,
            file_identity,
        );
        Ok((snap, guard, value))
    }

    /// Atomically take a snapshot and pin its `directory_root`.
    pub fn pin_snapshot(&self, container: &Container) -> (Snapshot, RootPinGuard) {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let snap = container.snapshot();
        let file_identity = snap.pager().file().identity().ok();
        let guard = self.pins.pin_roots(
            snap.commit_seq(),
            snap.directory_root(),
            Vec::new(),
            file_identity,
        );
        (snap, guard)
    }

    /// Currently staged in-memory candidate set, if any.
    pub fn candidates(&self) -> Option<CandidateSet> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).candidates.clone()
    }

    /// Discard any in-memory candidate set (e.g. after compaction or restart).
    pub fn clear_candidates(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).candidates = None;
    }

    fn set_candidates(&self, cands: CandidateSet) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).candidates = Some(cands);
    }

    /// Test hook: run `hook` while holding `gate` just after reading `snap` and before pinning.
    #[cfg(test)]
    pub(crate) fn read_and_pin_with_hook<T>(
        &self,
        container: &Container,
        hook: impl FnOnce(&Snapshot),
        extract: impl FnOnce(&Snapshot) -> Result<(Vec<PageId>, T)>,
    ) -> Result<(Snapshot, RootPinGuard, T)> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let snap = container.snapshot();
        hook(&snap);
        let file_identity = snap.pager().file().identity().ok();
        let (roots, value) = extract(&snap)?;
        let guard = self.pins.pin_roots(
            snap.commit_seq(),
            snap.directory_root(),
            roots,
            file_identity,
        );
        Ok((snap, guard, value))
    }
}

/// Safely probe whether the container's filesystem supports hole punching by creating, punching,
/// and removing a unique temporary sibling file. Never touches the live `.pga` file.
pub fn probe_punch_hole(container: &Container) -> bool {
    let vfs = container.vfs();
    if vfs.is_encrypted() {
        return false;
    }
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let ps = container.page_size();
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_suffix = format!(".punch-probe-{}-{seq}.tmp", pgarbor_common::time::process_id());
    let probe_path = sibling_path(container.path(), &probe_suffix);
    let file = match vfs.open(&probe_path, OpenMode::CreateNew) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let buf = vec![0x5Au8; ps as usize];
    let ok = file.write_all_at(0, &buf).is_ok()
        && file.punch_hole(0, u64::from(ps)).is_ok()
        && file.len().ok() == Some(u64::from(ps));
    drop(file);
    let _ = vfs.remove_file(&probe_path);
    ok
}

/// Coalesce strictly ascending `PageId`s into maximal contiguous `(byte_offset, byte_len)` ranges.
/// Page 0 (`PageId::NONE`) is rejected by skipping nothing below `PageId(1)` so superblock slots
/// `[0, 8192)` can never be included.
pub fn coalesce_page_ranges(page_size: u32, ids: &[PageId]) -> Vec<(u64, u64)> {
    let ps = u64::from(page_size);
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut iter = ids.iter().copied().filter(|id| !id.is_none());
    let Some(first) = iter.next() else {
        return out;
    };
    let mut run_start = first.0;
    let mut run_end = first.0;
    for id in iter {
        if id.0 == run_end {
            continue;
        }
        if id.0 == run_end.saturating_add(1) {
            run_end = id.0;
        } else {
            let count = run_end - run_start + 1;
            out.push((page_offset(page_size, PageId(run_start)), count.saturating_mul(ps)));
            run_start = id.0;
            run_end = id.0;
        }
    }
    let count = run_end - run_start + 1;
    out.push((page_offset(page_size, PageId(run_start)), count.saturating_mul(ps)));
    out
}

/// Step 1 of reclaim using an explicit monotonic timestamp (`now_mono`) alongside wall clock `now_us`.
pub fn reclaim_mark_at(
    container: &Container, resolver: &dyn RootResolver, coord: &ReclaimCoordinator,
    page_generation: u64, now_us: u64, now_mono: Instant,
) -> Result<(Snapshot, CandidateSet)> {
    let (snap, slots, pins, file_identity) = {
        let _gate = coord.gate.lock().unwrap_or_else(|e| e.into_inner());
        let snap = container.snapshot();
        let slots = read_slots(snap.pager().file(), container.path())?;
        let pins = coord.pins.snapshot_pins();
        let file_identity = snap.pager().file().identity().ok();
        (snap, slots, pins, file_identity)
    };

    let page_count = snap.page_count();
    let mut roots: Vec<NamedRoot> = Vec::new();
    let mut seen_dir_roots: BTreeSet<PageId> = BTreeSet::new();

    // S's directory tree and all embedded roots (heads, history, fork points, snapshots,
    // retained deleted branches).
    let cur_dir = snap.directory_root();
    if !cur_dir.is_none() && cur_dir.0 <= page_count && seen_dir_roots.insert(cur_dir) {
        roots.extend(collect_roots(&snap, cur_dir, resolver)?);
    }

    // Both superblock slots: keep the inactive valid slot's directory tree and all its roots too.
    for (idx, status) in slots.iter().enumerate() {
        if let SlotStatus::Valid(sb) = status {
            if sb.commit_seq <= snap.commit_seq()
                && !sb.directory_root.is_none()
                && sb.directory_root.0 <= page_count
                && seen_dir_roots.insert(sb.directory_root)
            {
                let mut slot_roots = collect_roots(&snap, sb.directory_root, resolver)?;
                for r in &mut slot_roots {
                    if r.label == "directory" {
                        r.label = format!("superblock slot {idx} directory");
                    }
                }
                roots.extend(slot_roots);
            }
        }
    }

    // Every pinned snapshot/root set belonging to this same file identity.
    for pin in &pins {
        if pin.file_identity != file_identity && file_identity.is_some() && pin.file_identity.is_some() {
            continue;
        }
        if !pin.directory_root.is_none()
            && pin.directory_root.0 <= page_count
            && seen_dir_roots.insert(pin.directory_root)
        {
            roots.extend(collect_roots(&snap, pin.directory_root, resolver)?);
        }
        for &pid in &pin.roots {
            if !pid.is_none() && pid.0 <= page_count {
                roots.push(NamedRoot { label: format!("pin {}", pin.id), root: pid });
            }
        }
    }

    let traced = trace(&snap, page_count, &roots, false)?;
    let candidates: Vec<PageId> = traced.reachable.iter_unmarked().collect();
    let set = CandidateSet {
        captured_at_us: now_us, captured_at_mono: now_mono, commit_seq: snap.commit_seq(),
        page_count, page_size: snap.page_size(), reachable_pages: traced.reachable.len(),
        file_identity, page_generation, candidates,
    };
    coord.set_candidates(set.clone());
    Ok((snap, set))
}

/// Step 1 of reclaim: atomically capture snapshot `S`, both superblock slots, and all pinned
/// `PageId` roots under `coord.gate`, enforcing monotonic grace via [`Instant::now`].
pub fn reclaim_mark(
    container: &Container, resolver: &dyn RootResolver, coord: &ReclaimCoordinator,
    page_generation: u64, now_us: u64,
) -> Result<(Snapshot, CandidateSet)> {
    reclaim_mark_at(container, resolver, coord, page_generation, now_us, Instant::now())
}

/// Compare reclaim candidates against `doctor` (report-only verification, C5).
/// Any page marked as a reclaim candidate that `doctor` considers reachable is a false candidate
/// and makes `agrees == false`.
pub fn compare_with_doctor(
    snap: &Snapshot,
    resolver: &dyn RootResolver,
    cands: &CandidateSet,
) -> Result<DoctorComparison> {
    let report = verify_snapshot(snap, resolver, VerifyLevel::Full)?;
    if let Some(err_issue) = report.errors().next() {
        return Err(error::corrupt(format!(
            "cannot verify reclaim candidates: doctor found error: {}",
            err_issue.message
        )));
    }
    let doctor_roots = collect_roots(snap, snap.directory_root(), resolver)?;
    let doctor_reach: ReachSet = trace(snap, snap.page_count(), &doctor_roots, false)?.reachable;
    let cand_set: BTreeSet<PageId> = cands.candidates.iter().copied().collect();

    let mut false_candidates = Vec::new();
    for &id in &cands.candidates {
        if doctor_reach.contains(id) {
            false_candidates.push(id);
        }
    }
    let mut only_in_doctor = Vec::new();
    for id in doctor_reach.iter_unmarked() {
        if !cand_set.contains(&id) {
            only_in_doctor.push(id);
        }
    }
    let agrees = false_candidates.is_empty();
    Ok(DoctorComparison {
        doctor_unreachable: doctor_reach.unmarked(),
        candidate_count: cands.candidates.len() as u64,
        false_candidates,
        only_in_doctor,
        agrees,
    })
}

/// Step 2 & 3 of reclaim: check maintenance lock, grace period (`wall.min(mono)`), identity,
/// generation, and `FEATURE_HISTORY_RECLAIM`, then report or hole-punch staged candidates.
pub fn reclaim_punch(
    container: &Container, coord: &ReclaimCoordinator, cfg: &ReclaimConfig, now_us: u64,
) -> Result<ReclaimReport> {
    reclaim_punch_at(container, coord, cfg, now_us, Instant::now())
}

/// [`reclaim_punch`] with an explicit monotonic timestamp (`now_mono`).
pub fn reclaim_punch_at(
    container: &Container, coord: &ReclaimCoordinator, cfg: &ReclaimConfig, now_us: u64, now_mono: Instant,
) -> Result<ReclaimReport> {
    let Some(_maint) = coord.try_lock_maintenance() else {
        let apparent_size_bytes = container.snapshot().pager().file_len().unwrap_or(0);
        let cands = coord.candidates();
        let sb = container.superblock();
        return Ok(ReclaimReport {
            mode: cfg.mode, commit_seq: cands.as_ref().map_or(sb.commit_seq, |c| c.commit_seq),
            page_count: cands.as_ref().map_or(sb.page_count, |c| c.page_count),
            reachable_pages: cands.as_ref().map_or(0, |c| c.reachable_pages),
            candidate_pages: cands.as_ref().map_or(0, |c| c.candidates.len() as u64),
            punched_pages: 0, punched_bytes: 0, grace_remaining_us: 0, punch_supported: true,
            skipped_reason: Some("compaction in progress".to_string()), doctor_comparison: None,
            apparent_size_bytes, apparent_size_warning: apparent_size_warning(apparent_size_bytes, cfg.max_file_bytes),
        });
    };
    reclaim_punch_locked_at(container, coord, &_maint, cfg, now_us, now_mono)
}

/// [`reclaim_punch_at`] when the caller already holds `coord.try_lock_maintenance()`.
pub fn reclaim_punch_locked_at(
    container: &Container, coord: &ReclaimCoordinator, _maint: &MutexGuard<'_, ()>,
    cfg: &ReclaimConfig, now_us: u64, now_mono: Instant,
) -> Result<ReclaimReport> {
    let apparent_size_bytes = container.snapshot().pager().file_len().unwrap_or(0);
    let apparent_warn = apparent_size_warning(apparent_size_bytes, cfg.max_file_bytes);
    let skipped = |commit_seq, page_count, reachable_pages, candidate_pages, grace_remaining_us, punch_supported, reason: &str| {
        Ok(ReclaimReport {
            mode: cfg.mode, commit_seq, page_count, reachable_pages, candidate_pages,
            punched_pages: 0, punched_bytes: 0, grace_remaining_us, punch_supported,
            skipped_reason: Some(reason.to_string()), doctor_comparison: None,
            apparent_size_bytes, apparent_size_warning: apparent_warn.clone(),
        })
    };
    let Some(cands) = coord.candidates() else {
        let sb = container.superblock();
        return skipped(sb.commit_seq, sb.page_count, 0, 0, 0, true, "no staged candidates");
    };
    let snap = container.snapshot();
    let current_identity = snap.pager().file().identity().ok();
    if check_file_identity_change(cands.file_identity, current_identity)
        || cands.page_generation != cfg.page_generation
        || cands.page_count > snap.page_count()
        || cands.page_size != snap.page_size()
    {
        coord.clear_candidates();
        return skipped(cands.commit_seq, cands.page_count, cands.reachable_pages, cands.candidates.len() as u64, 0, true, "file identity or generation changed");
    }
    let grace_us = cfg.effective_grace_us();
    let wall_elapsed_us = now_us.saturating_sub(cands.captured_at_us);
    let mono_elapsed_us = now_mono.saturating_duration_since(cands.captured_at_mono).as_micros().min(u64::MAX as u128) as u64;
    let grace_remaining_us = grace_us.saturating_sub(wall_elapsed_us.min(mono_elapsed_us));
    if grace_remaining_us > 0 {
        return skipped(cands.commit_seq, cands.page_count, cands.reachable_pages, cands.candidates.len() as u64, grace_remaining_us, true, "grace period not elapsed");
    }
    if cfg.mode == ReclaimMode::ReportOnly {
        return skipped(cands.commit_seq, cands.page_count, cands.reachable_pages, cands.candidates.len() as u64, 0, true, "report-only mode");
    }

    let Some(_punch_guard) = crate::backup::try_begin_punch(snap.db_uuid()) else {
        return skipped(cands.commit_seq, cands.page_count, cands.reachable_pages, cands.candidates.len() as u64, 0, true, "backup in progress");
    };

    container.inner.check_writable()?;

    // Fail closed: never punch holes in a file whose DURABLE superblock lacks
    // FEATURE_HISTORY_RECLAIM, or an older/recovering binary could open it without understanding
    // sparse holes.
    let durable_flags = container
        .inner
        .meta
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .durable_sb
        .feature_flags;
    if (durable_flags & FEATURE_HISTORY_RECLAIM) == 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot punch holes before FEATURE_HISTORY_RECLAIM is durably set in the superblock",
        ));
    }

    let ranges = coalesce_page_ranges(cands.page_size, &cands.candidates);
    let file = snap.pager().file();
    let mut punched_bytes = 0u64;
    for (offset, len) in ranges {
        match file.punch_hole(offset, len) {
            Ok(()) => punched_bytes = punched_bytes.saturating_add(len),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                return Ok(ReclaimReport {
                    mode: cfg.mode,
                    commit_seq: cands.commit_seq,
                    page_count: cands.page_count,
                    reachable_pages: cands.reachable_pages,
                    candidate_pages: cands.candidates.len() as u64,
                    punched_pages: 0,
                    punched_bytes: 0,
                    grace_remaining_us: 0,
                    punch_supported: false,
                    skipped_reason: Some("hole punching unsupported".to_string()),
                    doctor_comparison: None,
                    apparent_size_bytes,
                    apparent_size_warning: apparent_warn,
                });
            }
            Err(e) => return Err(error::write_failed(container.path(), &e)),
        }
    }

    let punched_pages = punched_bytes / u64::from(cands.page_size);
    coord.clear_candidates();
    Ok(ReclaimReport {
        mode: cfg.mode,
        commit_seq: cands.commit_seq,
        page_count: cands.page_count,
        reachable_pages: cands.reachable_pages,
        candidate_pages: cands.candidates.len() as u64,
        punched_pages,
        punched_bytes,
        grace_remaining_us: 0,
        punch_supported: true,
        skipped_reason: None,
        doctor_comparison: None,
        apparent_size_bytes,
        apparent_size_warning: apparent_warn,
    })
}

/// Run a full reclaim cycle: mark (if no candidates staged or in report-only mode), verify against
/// `doctor` in report-only mode, and punch if `cfg.mode == ReclaimMode::Punch` and the grace
/// period has elapsed.
pub fn reclaim_run(
    container: &Container,
    resolver: &dyn RootResolver,
    coord: &ReclaimCoordinator,
    cfg: &ReclaimConfig,
    now_us: u64,
) -> Result<ReclaimReport> {
    let (snap, cands) = match coord.candidates() {
        Some(existing) if cfg.mode == ReclaimMode::Punch => (container.snapshot(), existing),
        _ => {
            let Some(_maint) = coord.try_lock_maintenance() else {
                let sb = container.superblock();
                let apparent_size_bytes = container.snapshot().pager().file_len().unwrap_or(0);
                return Ok(ReclaimReport {
                    mode: cfg.mode,
                    commit_seq: sb.commit_seq,
                    page_count: sb.page_count,
                    reachable_pages: 0,
                    candidate_pages: 0,
                    punched_pages: 0,
                    punched_bytes: 0,
                    grace_remaining_us: 0,
                    punch_supported: true,
                    skipped_reason: Some("compaction in progress".to_string()),
                    doctor_comparison: None,
                    apparent_size_bytes,
                    apparent_size_warning: apparent_size_warning(apparent_size_bytes, cfg.max_file_bytes),
                });
            };
            reclaim_mark(container, resolver, coord, cfg.page_generation, now_us)?
        }
    };
    let doc_cmp = compare_with_doctor(&snap, resolver, &cands)?;
    if !doc_cmp.agrees {
        coord.clear_candidates();
        return Err(error::corrupt(format!(
            "reclaim aborted: {} candidate page(s) are reachable according to doctor",
            doc_cmp.false_candidates.len()
        )));
    }
    drop(snap);
    let mut rep = reclaim_punch(container, coord, cfg, now_us)?;
    rep.doctor_comparison = Some(doc_cmp);
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::format::consts::PAGE_HEADER_LEN;
    use crate::io::{FileIo, LockMode, MemVfs, OpenMode, Vfs};
    use crate::roots::PrefixU64Roots;
    use std::path::Path;
    use std::sync::mpsc;

    fn mk() -> (Arc<MemVfs>, Container) {
        let vfs = Arc::new(MemVfs::new());
        let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(vfs.clone(), Path::new("/db.pga"), &opts).unwrap();
        (vfs, c)
    }

    fn commit_kv(c: &Container, key: &[u8], val: &[u8], set_feature: bool) -> PageId {
        let mut w = c.begin_write().unwrap();
        let dkey = b"Rmain";
        let old = w
            .get(w.directory_root(), dkey)
            .unwrap()
            .map(|v| PageId(u64::from_le_bytes(v.as_slice().try_into().unwrap())))
            .unwrap_or(PageId::NONE);
        let nr = w.put(old, key, val).unwrap().root;
        let nd = w.put(w.directory_root(), dkey, &nr.0.to_le_bytes()).unwrap().root;
        w.set_directory_root(nd);
        if set_feature {
            w.require_feature(FEATURE_HISTORY_RECLAIM);
        }
        w.commit().unwrap();
        nr
    }

    #[test]
    fn coalesce_skips_none_and_merges_runs() {
        let ids = vec![PageId(0), PageId(1), PageId(2), PageId(3), PageId(6), PageId(7), PageId(10)];
        let ranges = coalesce_page_ranges(8192, &ids);
        assert_eq!(ranges, vec![(8192, 3 * 8192), (8192 + 5 * 8192, 2 * 8192), (8192 + 9 * 8192, 8192)]);
        assert!(coalesce_page_ranges(8192, &[]).is_empty());
    }

    #[test]
    fn thresholds_warnings_and_reserve() {
        assert_eq!(reclaim_garbage_threshold(0), RECLAIM_MIN_GARBAGE_BYTES);
        assert_eq!(reclaim_garbage_threshold(1024 * 1024 * 1024), 512 * 1024 * 1024);

        assert!(disk_usage_warning(79, 100, "history").is_none());
        assert!(disk_usage_warning(80, 100, "history").unwrap().contains("80%"));
        assert!(disk_usage_warning(95, 100, "disk").unwrap().contains("90%"));

        let limit = 1000;
        assert!(apparent_size_warning(249, limit).is_none());
        assert!(apparent_size_warning(250, limit).unwrap().contains("25%"));

        let reserve = DiskReserve { reserve_pages: 10 };
        assert_eq!(reserve.reserve_bytes(8192), 81920);
        let e = reserve.allow_write(81920, 8192, WritePurpose::Normal).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DISK_FULL);
        assert!(reserve.allow_write(81920, 8192, WritePurpose::HistoryTrim).is_ok());
        assert!(reserve.allow_write(0, 8192, WritePurpose::DropOrTruncate).is_ok());
        assert!(reserve.allow_write(81921, 8192, WritePurpose::Normal).is_ok());
    }

    #[test]
    fn report_only_agrees_with_doctor_and_respects_pins_and_grace() {
        let (vfs, c) = mk();
        let (resolver, coord, t0) = (PrefixU64Roots::new(b"R"), ReclaimCoordinator::new(), Instant::now());
        let grace = std::time::Duration::from_micros(RECLAIM_GRACE_US);
        let r1 = commit_kv(&c, b"k", b"v1", true);
        let _r2 = commit_kv(&c, b"k", b"v2", true);
        let _r3 = commit_kv(&c, b"k", b"v3", true);
        let pin = coord.pins().pin_roots(CommitSeq(2), PageId::NONE, vec![r1], c.snapshot().pager().file().identity().ok());
        let (snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 1_000_000, t0).unwrap();
        assert!(!cands.candidates.contains(&r1), "pinned PageId root must stay marked");
        let cmp = compare_with_doctor(&snap, &resolver, &cands).unwrap();
        assert!(cmp.agrees && cmp.only_in_doctor.contains(&r1), "false candidates: {:?}", cmp.false_candidates);
        let ro_cfg = ReclaimConfig { mode: ReclaimMode::ReportOnly, page_generation: 1, ..Default::default() };
        let rep = reclaim_punch_at(&c, &coord, &ro_cfg, 1_000_000 + RECLAIM_GRACE_US, t0 + grace).unwrap();
        assert_eq!((rep.punched_pages, rep.skipped_reason.as_deref()), (0, Some("report-only mode")));
        drop(pin);
        let (_snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 2_000_000, t0).unwrap();
        assert!(cands.candidates.contains(&r1));
        let punch_cfg = ReclaimConfig { mode: ReclaimMode::Punch, grace_us: 1, page_generation: 1, ..Default::default() };
        // Wall clock jumping forward past grace without monotonic progress must NOT punch.
        let spoof = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US, t0).unwrap();
        assert_eq!((spoof.punched_pages, spoof.grace_remaining_us), (0, RECLAIM_GRACE_US));
        let early = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US - 1, t0 + grace - std::time::Duration::from_micros(1)).unwrap();
        assert_eq!((early.punched_pages, early.grace_remaining_us), (0, 1));
        let done = reclaim_punch_at(&c, &coord, &punch_cfg, 2_000_000 + RECLAIM_GRACE_US, t0 + grace).unwrap();
        assert_eq!(done.punched_pages, cands.candidates.len() as u64);
        assert!(done.punch_supported);

        // Punched page is all zeros and fails checksum verification with XX001.
        let err = c.snapshot().pager().read_page_uncached(r1).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
        assert_eq!(err.detail.as_deref(), Some("page is all zeroes"));

        // Doctor still reports clean (unreachable zeroed pages are Info, not Error).
        let doc = c.verify(&resolver, VerifyLevel::Full).unwrap();
        assert!(doc.is_ok(), "{:?}", doc.issues);
        let bytes = vfs.read_bytes(Path::new("/db.pga")).unwrap();
        let start = page_offset(8192, r1) as usize;
        assert!(bytes[start..start + PAGE_HEADER_LEN].iter().all(|&b| b == 0));
    }

    #[test]
    fn atomic_read_and_pin_blocks_interleaved_reclaim() {
        let (_vfs, c) = mk();
        let resolver = PrefixU64Roots::new(b"R");
        let coord = ReclaimCoordinator::new();
        let r1 = commit_kv(&c, b"k", b"v1", true);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c_reader = c.clone();
        let coord_reader = coord.clone();
        let reader = std::thread::spawn(move || {
            coord_reader
                .read_and_pin_with_hook(
                    &c_reader,
                    |snap| {
                        entered_tx.send(snap.commit_seq()).unwrap();
                        release_rx.recv().unwrap();
                    },
                    |_snap| Ok((vec![r1], ())),
                )
                .unwrap()
        });

        assert_eq!(entered_rx.recv().unwrap(), CommitSeq(2));
        // Advance head twice while the reader is between snapshot read and pin registration.
        let _r2 = commit_kv(&c, b"k", b"v2", true);
        let _r3 = commit_kv(&c, b"k", b"v3", true);

        // Concurrent reclaim tries to mark; it MUST wait until reader finishes pinning r1.
        let (mark_tx, mark_rx) = mpsc::channel();
        let c_gc = c.clone();
        let coord_gc = coord.clone();
        let gc = std::thread::spawn(move || {
            let (_s, cands) = reclaim_mark(&c_gc, &resolver, &coord_gc, 0, 5_000_000).unwrap();
            mark_tx.send(cands).unwrap();
        });
        assert!(mark_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err());

        release_tx.send(()).unwrap();
        let (_snap, _guard, ()) = reader.join().unwrap();
        let cands = mark_rx.recv().unwrap();
        gc.join().unwrap();
        assert!(!cands.candidates.contains(&r1), "interleaved reclaim must see pinned r1");
    }

    #[test]
    fn punch_refused_without_feature_bit_and_invalidated_by_generation_change() {
        let (_vfs, c) = mk();
        let resolver = PrefixU64Roots::new(b"R");
        let coord = ReclaimCoordinator::new();
        let _r1 = commit_kv(&c, b"k", b"v1", false);
        let _r2 = commit_kv(&c, b"k", b"v2", false);
        let _r3 = commit_kv(&c, b"k", b"v3", false);

        let (t0, after) = (Instant::now(), Instant::now() + std::time::Duration::from_micros(RECLAIM_GRACE_US));
        let (_snap, cands) = reclaim_mark_at(&c, &resolver, &coord, 1, 0, t0).unwrap();
        assert!(!cands.candidates.is_empty());
        let mismatch = ReclaimConfig { mode: ReclaimMode::Punch, page_generation: 2, ..Default::default() };
        let rep = reclaim_punch_at(&c, &coord, &mismatch, RECLAIM_GRACE_US, after).unwrap();
        assert_eq!(rep.skipped_reason.as_deref(), Some("file identity or generation changed"));
        assert!(coord.candidates().is_none());
        reclaim_mark_at(&c, &resolver, &coord, 1, 0, t0).unwrap();
        let punch = ReclaimConfig { mode: ReclaimMode::Punch, page_generation: 1, ..Default::default() };
        let err = reclaim_punch_at(&c, &coord, &punch, RECLAIM_GRACE_US, after).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    }

    #[test]
    fn compact_and_reclaim_exclude_each_other() {
        let (_vfs, c) = mk();
        let resolver = PrefixU64Roots::new(b"R");
        let coord = ReclaimCoordinator::new();
        commit_kv(&c, b"k", b"v1", true);
        let guard = coord.lock_maintenance();
        let rep = reclaim_run(&c, &resolver, &coord, &ReclaimConfig::default(), 0).unwrap();
        assert_eq!(rep.skipped_reason.as_deref(), Some("compaction in progress"));
        drop(guard);
    }

    #[derive(Debug)]
    struct NoPunchFile(Box<dyn FileIo>);
    impl FileIo for NoPunchFile {
        fn identity(&self) -> io::Result<(u64, u64)> { self.0.identity() }
        fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> { self.0.read_at(o, b) }
        fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> { self.0.write_at(o, b) }
        fn sync_data(&self) -> io::Result<()> { self.0.sync_data() }
        fn sync_all(&self) -> io::Result<()> { self.0.sync_all() }
        fn len(&self) -> io::Result<u64> { self.0.len() }
        fn set_len(&self, l: u64) -> io::Result<()> { self.0.set_len(l) }
        fn try_lock(&self, m: LockMode) -> io::Result<()> { self.0.try_lock(m) }
        fn unlock(&self) -> io::Result<()> { self.0.unlock() }
    }

    #[derive(Debug)]
    struct NoPunchVfs(MemVfs);
    impl Vfs for NoPunchVfs {
        fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
            Ok(Box::new(NoPunchFile(self.0.open(p, m)?)))
        }
        fn exists(&self, p: &Path) -> io::Result<bool> { self.0.exists(p) }
        fn rename(&self, a: &Path, b: &Path) -> io::Result<()> { self.0.rename(a, b) }
        fn remove_file(&self, p: &Path) -> io::Result<()> { self.0.remove_file(p) }
        fn sync_dir(&self, d: &Path) -> io::Result<()> { self.0.sync_dir(d) }
    }

    #[test]
    fn unsupported_punch_hole_fails_safe() {
        let vfs: Arc<dyn Vfs> = Arc::new(NoPunchVfs(MemVfs::new()));
        let opts = CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(vfs, Path::new("/nopunch.pga"), &opts).unwrap();
        assert!(!probe_punch_hole(&c));
        commit_kv(&c, b"k", b"v1", true);
        commit_kv(&c, b"k", b"v2", true);
        commit_kv(&c, b"k", b"v3", true);
        let coord = ReclaimCoordinator::new();
        let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };
        let t0 = Instant::now();
        reclaim_mark_at(&c, &PrefixU64Roots::new(b"R"), &coord, 0, 0, t0).unwrap();
        let rep = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, t0 + std::time::Duration::from_micros(RECLAIM_GRACE_US)).unwrap();
        assert!(!rep.punch_supported);
        assert_eq!(rep.punched_pages, 0);
        assert_eq!(rep.skipped_reason.as_deref(), Some("hole punching unsupported"));
    }

    #[test]
    fn punch_checks_durable_feature_bit_not_deferred_in_memory_sb() {
        let (_vfs, c) = mk();
        let resolver = PrefixU64Roots::new(b"R");
        let coord = ReclaimCoordinator::new();
        // Durable commits lack FEATURE_HISTORY_RECLAIM.
        let _r1 = commit_kv(&c, b"k", b"v1", false);
        let _r2 = commit_kv(&c, b"k", b"v2", false);
        // Deferred commit sets FEATURE_HISTORY_RECLAIM only in memory.
        {
            let mut w = c.begin_write().unwrap();
            let nr = w.put(w.directory_root(), b"k", b"v3").unwrap().root;
            w.set_directory_root(nr);
            w.require_feature(FEATURE_HISTORY_RECLAIM);
            w.commit_deferred().unwrap();
        }
        let (t0, after) = (Instant::now(), Instant::now() + std::time::Duration::from_micros(RECLAIM_GRACE_US));
        reclaim_mark_at(&c, &resolver, &coord, 0, 0, t0).unwrap();
        let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };
        let err = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
        c.flush_durable().unwrap();
        let rep = reclaim_punch_at(&c, &coord, &cfg, RECLAIM_GRACE_US, after).unwrap();
        assert!(rep.skipped_reason.is_none());
    }
}
