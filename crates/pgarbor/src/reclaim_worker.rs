//! Online history trimming and hole-punch space reclamation worker (issue #191).
//!
//! Wraps [`pgarbor_core::Engine::reclaim_coordinator`], [`reclaim_mark`], [`reclaim_punch`], and
//! canonical `H` commit-history trimming (24h window, 1 GiB cap, strict 10-min floor and grace).
//! Skips closed, read-only, encrypted, in-memory (by default), or non-hole-punching containers
//! cleanly without errors.

use pgarbor_branches::history::{HistoryPolicy, TrimHistoryReport};
use pgarbor_branches::{directory, BranchRootResolver};
use pgarbor_common::time::Instant;
use pgarbor_common::{KvRead, Result, SqlState};
use pgarbor_storage::format::consts::FEATURE_HISTORY_RECLAIM;
use pgarbor_storage::gc::reclaim::{reclaim_mark_at, reclaim_punch_locked_at};
use pgarbor_storage::gc::{
    probe_punch_hole, ReclaimConfig, ReclaimMode, ReclaimReport,
    DEFAULT_HISTORY_SIZE_BYTES, DEFAULT_HISTORY_WINDOW_US, EXT4_ASSUMED_MAX_FILE_BYTES,
    HISTORY_FLOOR_US, RECLAIM_GRACE_US,
};
use std::time::Duration;

use crate::database::Database;

/// Default interval between background online reclaim passes (60 seconds).
pub const DEFAULT_RECLAIM_INTERVAL: Duration = Duration::from_mins(1);

/// Configuration for [`Database::run_reclaim_pass`] and [`ReclaimWorker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimWorkerConfig {
    pub interval: Duration,
    pub history_window_us: u64,
    pub history_size_bytes: u64,
    /// Clamped to >= [`HISTORY_FLOOR_US`] (10 min).
    pub history_floor_us: u64,
    /// Clamped to >= [`RECLAIM_GRACE_US`] (10 min).
    pub grace_us: u64,
    pub mode: ReclaimMode,
    pub trim_history: bool,
    pub disk_pressure: bool,
    /// Optional explicit history-size estimate (defaults to container file length).
    pub estimated_history_bytes: Option<u64>,
    /// Skip in-memory databases (`host_path().is_none()`) cleanly.
    pub skip_in_memory: bool,
}

impl Default for ReclaimWorkerConfig {
    fn default() -> Self {
        Self {
            interval: DEFAULT_RECLAIM_INTERVAL,
            history_window_us: DEFAULT_HISTORY_WINDOW_US,
            history_size_bytes: DEFAULT_HISTORY_SIZE_BYTES,
            history_floor_us: HISTORY_FLOOR_US,
            grace_us: RECLAIM_GRACE_US,
            mode: ReclaimMode::Punch,
            trim_history: true,
            disk_pressure: false,
            estimated_history_bytes: None,
            skip_in_memory: true,
        }
    }
}

impl ReclaimWorkerConfig {
    /// Canonical [`HistoryPolicy`] strictly enforcing [`HISTORY_FLOOR_US`].
    pub fn history_policy(&self) -> HistoryPolicy {
        HistoryPolicy { window_us: self.history_window_us, max_size_bytes: self.history_size_bytes, floor_us: self.history_floor_us.max(HISTORY_FLOOR_US), enabled: true }
    }
}

/// Summary of one [`Database::run_reclaim_pass`] execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReclaimPassReport {
    pub trim: Option<TrimHistoryReport>,
    pub reclaim: Option<ReclaimReport>,
    pub skipped_reason: Option<String>,
}

fn skipped_pass(reason: &str) -> ReclaimPassReport {
    ReclaimPassReport { skipped_reason: Some(reason.to_string()), ..Default::default() }
}

/// Read-only precheck so idle containers avoid spurious commits in `Engine::trim_history`.
fn has_trimmable_history(dir: &dyn KvRead, policy: &HistoryPolicy, now_us: u64, estimated_bytes: u64, disk_pressure: bool) -> Result<bool> {
    let floor_us = policy.effective_floor_us();
    let (floor_cutoff, window_cutoff) = (now_us.saturating_sub(floor_us), now_us.saturating_sub(policy.window_us.max(floor_us)));
    let over_size = policy.max_size_bytes > 0 && estimated_bytes > policy.max_size_bytes;
    for branch in directory::list(dir, true)? {
        let entries = directory::list_history(dir, &branch.id)?;
        if entries.len() > 1 && entries[..entries.len() - 1].iter().any(|e| e.time_us < floor_cutoff && (e.time_us < window_cutoff || over_size || disk_pressure)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn run_reclaim_pass_inner(db: &Database, cfg: &ReclaimWorkerConfig, now_us: u64, now_mono: Instant, do_probe: bool) -> Result<ReclaimPassReport> {
    let engine = db.engine();
    if engine.is_closed() { return Ok(skipped_pass("database is closed")); }
    if engine.is_read_only() { return Ok(skipped_pass("read-only database")); }
    let container = engine.container();
    if container.vfs().is_encrypted() { return Ok(skipped_pass("encrypted VFS unsupported")); }
    if cfg.skip_in_memory && container.host_path().is_none() { return Ok(skipped_pass("in-memory database")); }
    if do_probe && !probe_punch_hole(container) { return Ok(skipped_pass("hole punching unsupported")); }
    let snap = container.snapshot();
    let trim = if cfg.trim_history {
        let policy = cfg.history_policy();
        let est = cfg.estimated_history_bytes.unwrap_or_else(|| snap.pager().file_len().unwrap_or(0));
        if has_trimmable_history(&snap.directory(), &policy, now_us, est, cfg.disk_pressure)? {
            Some(engine.trim_history(&policy, now_us, est, cfg.disk_pressure)?)
        } else { None }
    } else { None };
    drop(snap);
    if (container.superblock().feature_flags & FEATURE_HISTORY_RECLAIM) == 0 {
        return Ok(ReclaimPassReport { trim, reclaim: None, skipped_reason: Some("FEATURE_HISTORY_RECLAIM not enabled".into()) });
    }
    engine.enable_history_reclaim();
    if engine.has_active_pre_reclaim_snapshot() {
        return Ok(ReclaimPassReport { trim, reclaim: None, skipped_reason: Some("pre-reclaim snapshot still active".into()) });
    }
    let coord = engine.reclaim_coordinator();
    let Some(maint) = coord.try_lock_maintenance() else {
        return Ok(ReclaimPassReport { trim, reclaim: None, skipped_reason: Some("compaction in progress".into()) });
    };
    let page_generation = directory::file_identity(&container.snapshot().directory())?.map_or(0, |r| r.page_generation);
    if coord.candidates().is_none() {
        if container.has_pending_durable() { container.flush_durable()?; }
        let (_s, cands) = reclaim_mark_at(container, &BranchRootResolver, coord, page_generation, now_us, now_mono)?;
        if cands.candidates.is_empty() {
            coord.clear_candidates();
            return Ok(ReclaimPassReport { trim, reclaim: None, skipped_reason: Some("no unreachable candidates".into()) });
        }
    }
    let gc_cfg = ReclaimConfig { mode: cfg.mode, grace_us: cfg.grace_us.max(RECLAIM_GRACE_US), max_file_bytes: EXT4_ASSUMED_MAX_FILE_BYTES, page_generation };
    match reclaim_punch_locked_at(container, coord, &maint, &gc_cfg, now_us, now_mono) {
        Ok(rep) => Ok(ReclaimPassReport { trim, skipped_reason: rep.skipped_reason.clone(), reclaim: Some(rep) }),
        Err(e) if e.sqlstate == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
            Ok(ReclaimPassReport { trim, reclaim: None, skipped_reason: Some("FEATURE_HISTORY_RECLAIM not yet durable".into()) })
        }
        Err(e) => Err(e),
    }
}

impl Database {
    /// Run one synchronous history-trim and mark/punch reclaim pass at `now_us` (Unix us),
    /// enforcing monotonic grace via [`Instant::now`].
    pub fn run_reclaim_pass(&self, cfg: &ReclaimWorkerConfig, now_us: u64) -> Result<ReclaimPassReport> {
        run_reclaim_pass_inner(self, cfg, now_us, Instant::now(), true)
    }

    /// Run one synchronous reclaim pass with an explicit monotonic timestamp (`now_mono`).
    pub fn run_reclaim_pass_at(&self, cfg: &ReclaimWorkerConfig, now_us: u64, now_mono: Instant) -> Result<ReclaimPassReport> {
        run_reclaim_pass_inner(self, cfg, now_us, now_mono, true)
    }
}

/// Background online reclaim worker handle; stops cleanly on [`Self::stop`] or [`Drop`].
pub struct ReclaimWorker {
    #[cfg(not(target_arch = "wasm32"))]
    stop: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    #[cfg(not(target_arch = "wasm32"))]
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    running: bool,
}

impl ReclaimWorker {
    fn inactive() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            stop: std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            #[cfg(not(target_arch = "wasm32"))]
            thread: std::sync::Mutex::new(None),
            running: false,
        }
    }

    pub fn is_running(&self) -> bool { self.running }

    /// Spawn the background reclaim thread on writable non-`wasm32` host containers.
    /// Returns an inactive handle without error when skipped (in-memory, read-only, encrypted,
    /// unsupported hole punching, or `wasm32`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start(db: Database, cfg: ReclaimWorkerConfig) -> Result<Self> {
        use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
        use pgarbor_common::PgError;
        let (engine, container) = (db.engine(), db.engine().container());
        if engine.is_closed() || engine.is_read_only() || container.vfs().is_encrypted()
            || (cfg.skip_in_memory && container.host_path().is_none()) || !probe_punch_hole(container)
        {
            return Ok(Self::inactive());
        }
        let interval = cfg.interval.max(Duration::from_millis(100));
        let stop = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let stop_bg = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new().name("pgarbor-reclaim".into()).spawn(move || loop {
            let (mu, cv) = &*stop_bg;
            let guard = mu.lock().unwrap_or_else(|e| e.into_inner());
            if *guard || db.engine().is_closed() { break; }
            let (guard, _) = cv.wait_timeout(guard, interval).unwrap_or_else(|e| e.into_inner());
            if *guard || db.engine().is_closed() { break; }
            drop(guard);
            let now_us = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
            let _ = run_reclaim_pass_inner(&db, &cfg, now_us, Instant::now(), false);
        }).map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("failed to spawn reclaim worker thread: {e}")))?;
        Ok(Self { stop, thread: std::sync::Mutex::new(Some(handle)), running: true })
    }

    #[cfg(target_arch = "wasm32")]
    pub fn start(_db: Database, _cfg: ReclaimWorkerConfig) -> Result<Self> { Ok(Self::inactive()) }

    pub fn stop(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (mu, cv) = &*self.stop;
            let mut stopped = mu.lock().unwrap_or_else(|e| e.into_inner());
            if *stopped { return; }
            *stopped = true;
            drop(stopped);
            cv.notify_all();
            let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(handle) = handle { let _ = handle.join(); }
        }
    }
}

impl Drop for ReclaimWorker {
    fn drop(&mut self) { self.stop(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{OpenOptions, SyncMode, VerifyLevel};
    use pgarbor_branches::history::{advance_head_with_history, TrimReason};
    use pgarbor_branches::{BranchRef, OpCtx, POSTGRES_DATABASE_OID};
    use pgarbor_common::{CommitSeq, PageId};
    use pgarbor_storage::backup::{start_backup, stop_backup};
    use pgarbor_storage::format::consts::{page_offset, PAGE_HEADER_LEN};

    fn commit_hist(db: &Database, key: &[u8], val: &[u8], clock_us: u64) -> PageId {
        let engine = db.engine();
        let rec = engine.branches().get(&BranchRef::name("main")).unwrap();
        let mut w = engine.container().begin_write().unwrap();
        let new_data = w.put(rec.data_root, key, val).unwrap().root;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: clock_us / 1_000 };
        let dir = w.directory_root();
        let new_dir = {
            let mut t = w.tree(dir);
            advance_head_with_history(&mut t, &ctx, &rec.id, rec.generation, POSTGRES_DATABASE_OID, new_data, clock_us).unwrap();
            t.root()
        };
        w.require_feature(FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        w.commit().unwrap();
        new_data
    }

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf, Database) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reclaim.pga");
        let db = Database::create(&path, OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() }).unwrap();
        (dir, path, db)
    }

    struct BackupTestGuard(&'static str);
    impl Drop for BackupTestGuard {
        fn drop(&mut self) { let _ = stop_backup(self.0); }
    }

    #[test]
    fn skips_in_memory_read_only_and_feature_unset_cleanly() {
        let mem = Database::in_memory().unwrap();
        let cfg = ReclaimWorkerConfig::default();
        assert_eq!(mem.run_reclaim_pass(&cfg, 0).unwrap().skipped_reason.as_deref(), Some("in-memory database"));
        assert!(!ReclaimWorker::start(mem, cfg.clone()).unwrap().is_running());

        let (_dir, path, db) = temp_db();
        assert_eq!(db.run_reclaim_pass(&cfg, 0).unwrap().skipped_reason.as_deref(), Some("FEATURE_HISTORY_RECLAIM not enabled"));
        db.close().unwrap();
        drop(db);

        let ro = Database::open(&path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
        assert_eq!(ro.run_reclaim_pass(&cfg, 0).unwrap().skipped_reason.as_deref(), Some("read-only database"));
        assert!(!ReclaimWorker::start(ro, cfg).unwrap().is_running());
    }

    #[test]
    fn trims_expired_history_and_enforces_ten_minute_floor() {
        let (_dir, _path, db) = temp_db();
        let now = 500_000_000_000u64;
        let hour = 3_600_000_000u64;
        commit_hist(&db, b"a", b"old_win", now - 25 * hour);
        commit_hist(&db, b"a", b"old_sz", now - 2 * hour);
        commit_hist(&db, b"a", b"floor_keep", now - 5 * 60 * 1_000_000);
        commit_hist(&db, b"a", b"head", now);

        // Size cap + tiny floor_us + disk_pressure still MUST protect entries inside 10 minutes.
        let cfg = ReclaimWorkerConfig {
            history_window_us: 24 * hour,
            history_size_bytes: 512,
            history_floor_us: 1,
            disk_pressure: true,
            estimated_history_bytes: Some(1_000),
            ..ReclaimWorkerConfig::default()
        };
        let rep = db.run_reclaim_pass(&cfg, now).unwrap();
        let trim = rep.trim.expect("history trimmed");
        assert_eq!(trim.reason, TrimReason::Time);
        assert_eq!(trim.removed_entries, 2);
        assert_eq!(trim.remaining_entries, 2);
        assert_eq!(trim.floor_protected_entries, 2);
        assert!(db.engine().branches().verify(VerifyLevel::Full).unwrap().is_ok());
    }

    #[test]
    fn reclaim_respects_pins_grace_backup_guard_and_passes_doctor() {
        let (_dir, path, db) = temp_db();
        let t0 = 1_700_000_000_000_000u64;
        let r1 = commit_hist(&db, b"k", b"old", t0);
        commit_hist(&db, b"k", b"mid", t0 + 1_000_000);
        commit_hist(&db, b"k", b"new", t0 + 2_000_000);
        db.engine().purge_history_before(None, t0 + 2_000_000, t0 + 2_000_000).unwrap();
        commit_hist(&db, b"k", b"newest", t0 + 2_500_000);

        let cfg = ReclaimWorkerConfig { trim_history: false, grace_us: 1, ..ReclaimWorkerConfig::default() };
        let coord = db.engine().reclaim_coordinator();
        let fid = db.engine().container().snapshot().pager().file().identity().ok();
        let pin = coord.pins().pin_roots(CommitSeq(2), PageId::NONE, vec![r1], fid);
        let pinned_rep = db.run_reclaim_pass(&cfg, t0 + 3_000_000).unwrap();
        assert!(!coord.candidates().unwrap().candidates.contains(&r1));
        assert_eq!(pinned_rep.reclaim.unwrap().grace_remaining_us, RECLAIM_GRACE_US);
        drop(pin);
        coord.clear_candidates();

        // Mark without pin, verify 10-min grace enforcement (even with grace_us = 1).
        let mark_t = t0 + 4_000_000;
        let mono_t0 = Instant::now();
        let grace_dur = Duration::from_micros(RECLAIM_GRACE_US);
        let staged = db.run_reclaim_pass_at(&cfg, mark_t, mono_t0).unwrap();
        assert_eq!(staged.reclaim.unwrap().grace_remaining_us, RECLAIM_GRACE_US);
        let early = db.run_reclaim_pass_at(&cfg, mark_t + RECLAIM_GRACE_US - 1, mono_t0 + grace_dur - Duration::from_micros(1)).unwrap();
        assert_eq!(early.reclaim.unwrap().grace_remaining_us, 1);

        // Active backup pauses punching cleanly while keeping staged candidates intact.
        let backup_guard = BackupTestGuard("reclaim-worker-backup-pause");
        start_backup("reclaim-worker-backup-pause", &db.engine().container().snapshot());
        let paused = db.run_reclaim_pass_at(&cfg, mark_t + RECLAIM_GRACE_US, mono_t0 + grace_dur).unwrap();
        assert_eq!(paused.skipped_reason.as_deref(), Some("backup in progress"));
        assert_eq!(paused.reclaim.unwrap().punched_pages, 0);
        assert!(coord.candidates().is_some());
        drop(backup_guard);

        // Once backup stops, staged candidates punch and doctor verification stays clean.
        let punched = db.run_reclaim_pass_at(&cfg, mark_t + RECLAIM_GRACE_US, mono_t0 + grace_dur).unwrap();
        let rep = punched.reclaim.expect("punch report");
        assert!(rep.skipped_reason.is_none() && rep.punched_pages > 0 && rep.punch_supported);
        let bytes = std::fs::read(&path).unwrap();
        let off = page_offset(db.engine().container().page_size(), r1) as usize;
        assert!(bytes[off..off + PAGE_HEADER_LEN].iter().all(|&b| b == 0));
        let doc = db.engine().branches().verify(VerifyLevel::Full).unwrap();
        assert!(doc.is_ok(), "doctor issues: {:?}", doc.issues);

        let worker = ReclaimWorker::start(db.clone(), ReclaimWorkerConfig { interval: Duration::from_secs(30), ..cfg }).unwrap();
        assert!(worker.is_running());
        worker.stop();
        db.close().unwrap();
    }
}
