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
use std::collections::BTreeSet;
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

#[path = "reclaim_pins.rs"]
mod pins;

pub use pins::{
    apparent_size_warning, check_file_identity_change, disk_usage_warning,
    reclaim_garbage_threshold, DiskReserve, PinnedRoots, RootPinGuard, RootPinTable, WritePurpose,
};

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
        if let SlotStatus::Valid(sb) = status
            && sb.commit_seq <= snap.commit_seq()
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
#[path = "reclaim_tests.rs"]
mod tests;
