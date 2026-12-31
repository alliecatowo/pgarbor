//! `Container`: the open `.pga` file. Lease STO-13 (`create_with`, `open_with`); every other body
//! here is implemented.
//!
//! Concurrency model (CONTRACT):
//! - `Container` is `Clone + Send + Sync` (an `Arc` handle). One engine instance per file per
//!   process; other processes are excluded by the OS lock (STORE-12).
//! - Readers: `snapshot()` takes the state `RwLock` for reading only long enough to clone the
//!   current `Arc<Pager>` + `Superblock`; reads then proceed lock-free (cache shards have
//!   their own mutexes).
//! - Writer: `begin_write()` locks the writer `Mutex` for the life of the `WriteTxn` (one writer
//!   at a time; others block). Publishing a commit takes the state `RwLock` for writing briefly.
//!   Compaction holds the writer mutex for its whole duration.
//! - Poisoning: after an I/O failure that leaves the on-disk commit state ambiguous (see
//!   `write.rs`), all further `begin_write`/`compact` calls fail with `error::poisoned`; snapshots
//!   keep working. Reopening runs recovery.
use crate::container::options::{
    CompactOptions, CompactReport, CreateOptions, OpenOptions, RecoveryReport, SyncMode,
};
use crate::container::pins::PinTable;
use crate::container::snapshot::Snapshot;
use crate::container::write::WriteTxn;
use crate::doctor::report::{DoctorReport, Issue, IssueSeverity, SpaceReport};
use crate::gc::trace::ReachSet;
use crate::error;
use crate::format::consts::SUPERBLOCK_SLOT_SIZE;
use crate::format::superblock::Superblock;
#[cfg(not(target_arch = "wasm32"))]
use crate::io::OsVfs;
use crate::io::{Vfs, WalSyncMethod};
use crate::pager::{Pager, PagerStats};
use crate::roots::RootResolver;
use crate::container::options::VerifyLevel;
use pgarbor_common::{CommitSeq, DatabaseUuid, PgError, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

/// Published state: what new snapshots/writers start from.
#[derive(Debug, Clone)]
pub(crate) struct ContainerState {
    pub(crate) pager: Arc<Pager>,
    pub(crate) sb: Superblock,
    /// Slot holding `sb`; the next commit writes `1 - slot`.
    pub(crate) slot: usize,
}

/// Writer-exclusive state guarded by the writer mutex.
#[derive(Debug)]
pub(crate) struct WriterState {
    /// Commits published by this process (diagnostics).
    pub(crate) commits: u64,
}

impl WriterState {
    pub(crate) fn new() -> Self {
        Self { commits: 0 }
    }
}

/// Leaf metadata tracking durable vs pending superblock commits. Never held across I/O or while
/// acquiring any other lock, so `commit_deferred()` never waits behind `flush_durable()` fsyncs.
#[derive(Debug)]
pub(crate) struct DurabilityMeta {
    /// Latest superblock known to be durably written to `durable_slot`.
    pub(crate) durable_sb: Superblock,
    /// Slot holding `durable_sb`; the next durable superblock write goes to `1 - durable_slot`.
    pub(crate) durable_slot: usize,
    /// Weak handle to the `Pager` generation `durable_sb` and `pending_durable` belong to.
    pub(crate) durable_pager: Weak<Pager>,
    /// Latest commit published in memory whose pages and superblock slot have not yet been synced.
    pub(crate) pending_durable: Option<Superblock>,
}

impl DurabilityMeta {
    pub(crate) fn new(pager: &Arc<Pager>, sb: Superblock, slot: usize) -> Self {
        Self {
            durable_sb: sb,
            durable_slot: slot,
            durable_pager: Arc::downgrade(pager),
            pending_durable: None,
        }
    }

    pub(crate) fn durable_pager_is(&self, pager: &Arc<Pager>) -> bool {
        self.durable_pager.upgrade().is_some_and(|p| Arc::ptr_eq(&p, pager))
    }

    /// Reconcile durability tracking after an out-of-band durable generation swap (`compact`).
    /// Only compaction replaces the `Pager` generation and advances `commit_seq` past tracked.
    pub(crate) fn sync_after_compaction(&mut self, pager: &Arc<Pager>, sb: &Superblock, slot: usize) {
        if self.durable_pager_is(pager) {
            return;
        }
        let tracked = self.pending_durable.as_ref().map_or(self.durable_sb.commit_seq, |p| p.commit_seq);
        if sb.commit_seq > tracked {
            self.durable_sb = *sb;
            self.durable_slot = slot;
            self.durable_pager = Arc::downgrade(pager);
            self.pending_durable = None;
        } else if self.durable_pager.strong_count() == 0 {
            self.durable_pager = Arc::downgrade(pager);
        }
    }
}

pub(crate) struct ContainerInner {
    pub(crate) vfs: Arc<dyn Vfs>,
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) sync: SyncMode,
    pub(crate) cache_pages: usize,
    pub(crate) spill_threshold: usize,
    pub(crate) state: RwLock<ContainerState>,
    pub(crate) writer: Mutex<WriterState>,
    /// Serializes durability barriers (`pwrite` deferred -> `sync_data` -> `write_slot` -> `sync_data`).
    /// Lock order: `writer -> slot_sync -> write_mu -> {in_flight, deferred}` and leaf `{meta, state}`.
    /// `commit_deferred()` never acquires `slot_sync`, and `flush_durable()` never acquires `writer`.
    pub(crate) slot_sync: Mutex<()>,
    /// Leaf lock protecting `durable_sb`, `durable_slot`, `durable_pager`, and `pending_durable`.
    pub(crate) meta: Mutex<DurabilityMeta>,
    pub(crate) poison: Mutex<Option<String>>,
    pub(crate) pins: PinTable,
    pub(crate) recovery: RecoveryReport,
    /// Lock-free mirror of `meta.pending_durable.is_some()` for the background checkpointer.
    pub(crate) has_pending: AtomicBool,
    /// Edge-triggered flag to avoid notifying the checkpointer on every commit past wake threshold.
    pub(crate) flush_requested: AtomicBool,
    /// Optional micro-WAL handle (`PGAWAL01` or `PGAWAL02`).
    /// Lock order: `writer -> slot_sync -> wal_group_mu -> wal -> write_mu -> {in_flight, deferred} -> {meta, state}`.
    pub(crate) wal: Mutex<Option<crate::wal::WalBackend>>,
    /// Leader/follower WAL group commit coordinator when `PGAWAL02` is active.
    pub(crate) wal_group: crate::wal::WalGroupCommit,
    /// `wal_sync_method` used for micro-WAL durability barriers (updated live on `SIGHUP`).
    pub(crate) wal_sync_method: std::sync::atomic::AtomicU8,
    /// Validated WAL, file-descriptor, and page-integrity GUC snapshot.
    pub(crate) wal_settings: crate::wal_config::AtomicWalSettings,
    /// Validated async I/O, extension path, scan, and diagnostic GUC snapshot.
    pub(crate) io_settings: crate::io_config::AtomicIoSettings,
    /// Pre-allocated ring capacity in bytes for `PGAWAL02`.
    pub(crate) wal_ring_bytes: u64,
    /// `page_generation` stamped in the attached micro-WAL header.
    pub(crate) wal_page_generation: std::sync::atomic::AtomicU64,
    /// Set inside `meta` when `commit_deferred()` lands an unlogged commit; cleared when `pending_durable` clears.
    pub(crate) unlogged_deferred: AtomicBool,
    /// Optional non-blocking callback registered by the engine's background checkpointer.
    pub(crate) flush_waker: OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ContainerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerInner")
            .field("path", &self.path)
            .field("read_only", &self.read_only)
            .field("sync", &self.sync)
            .field("cache_pages", &self.cache_pages)
            .field("spill_threshold", &self.spill_threshold)
            .field("recovery", &self.recovery)
            .field("has_pending", &self.has_pending.load(Ordering::Relaxed))
            .finish()
    }
}

impl ContainerInner {
    /// Current published state (clone).
    pub(crate) fn current(&self) -> ContainerState {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// Replace the published state (after a durable commit or compaction swap).
    pub(crate) fn publish(&self, st: ContainerState) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = st;
    }
    /// Mark the container unusable for writes; the first reason is kept.
    pub(crate) fn poison(&self, reason: String) {
        let mut p = self.poison.lock().unwrap_or_else(|e| e.into_inner());
        if p.is_none() {
            *p = Some(reason);
        }
    }
    pub(crate) fn poison_reason(&self) -> Option<String> {
        self.poison.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// `Err(error::poisoned)` if poisoned, `Err(error::read_only)` if read-only.
    pub(crate) fn check_writable(&self) -> Result<()> {
        if let Some(r) = self.poison_reason() {
            return Err(error::poisoned(&self.path, &r));
        }
        if self.read_only {
            return Err(error::read_only(&self.path));
        }
        Ok(())
    }
    pub(crate) fn syncing(&self) -> bool {
        self.sync == SyncMode::Full
    }
    pub(crate) fn wake_checkpointer(&self) {
        if !self.flush_requested.swap(true, Ordering::AcqRel)
            && let Some(wake) = self.flush_waker.get() { wake(); }
    }
    /// Non-blockingly wake the background checkpointer past `DEFERRED_WAKE_BYTES`.
    pub(crate) fn maybe_wake_checkpointer(&self, buffered_bytes: u64) {
        if buffered_bytes >= crate::pager::pager::DEFERRED_WAKE_BYTES as u64 { self.wake_checkpointer(); }
    }
    /// Flush any deferred superblock commit without holding `self.writer`.
    /// Strict ordering: drain deferred -> `in_flight` -> encode & `pwrite` -> `sync_data` (pages)
    /// -> `write_slot` -> `sync_data` (superblock), serialized only on `self.slot_sync` so
    /// `commit_deferred()` writers never stall behind `pwrite` or APFS `F_FULLFSYNC` barriers.
    pub(crate) fn flush_durable_seq(&self) -> Result<CommitSeq> {
        if self.read_only {
            return Ok(self.current().sb.commit_seq);
        }
        if let Some(r) = self.poison_reason() {
            return Err(error::poisoned(&self.path, &r));
        }
        let _dur = self.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = self.poison_reason() {
            return Err(error::poisoned(&self.path, &r));
        }

        // Phase 1 (microseconds, WITHOUT writer lock): capture the pending target superblock
        // and current pager generation from leaf `meta`.
        let st = self.current();
        let (target, durable_seq) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&st.pager, &st.sb, st.slot);
            let hp = meta.pending_durable.is_some();
            self.has_pending.store(hp, Ordering::Release);
            if !hp { self.unlogged_deferred.store(false, Ordering::Release); }
            (meta.pending_durable, meta.durable_sb.commit_seq)
        };
        if target.is_none() && st.pager.deferred_page_count() == 0 {
            return Ok(durable_seq);
        }

        // Phase 2 (WITHOUT writer lock): drain deferred pages into `in_flight` (keeping them
        // readable in memory), CRC32C-encode + `pwrite` them, then run the first `sync_data()`.
        self.flush_requested.store(false, Ordering::Release);
        st.pager.flush_deferred_detached()?;
        let Some(sb) = target else {
            return Ok(durable_seq);
        };
        if self.syncing()
            && let Err(e) = st.pager.sync_barrier()
        {
            self.poison(format!("fsync before deferred superblock failed: {}", e.message));
            return Err(e);
        }

        // Phase 3 (under `slot_sync`, WITHOUT writer lock): skip if compaction or a syncing commit
        // already moved past `sb`; otherwise write the inactive superblock slot and sync it.
        if let Some(r) = self.poison_reason() {
            return Err(error::poisoned(&self.path, &r));
        }
        let cur = self.current();
        let slot = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&cur.pager, &cur.sb, cur.slot);
            if !meta.durable_pager_is(&st.pager) || meta.durable_sb.commit_seq >= sb.commit_seq {
                self.has_pending.store(meta.pending_durable.is_some(), Ordering::Release);
                return Ok(meta.durable_sb.commit_seq);
            }
            1 - meta.durable_slot
        };
        let image = sb.encode()?;
        if let Err(e) = st.pager.write_slot(slot, &image) {
            self.poison(format!("deferred superblock write to slot {slot} failed: {}", e.message));
            return Err(e);
        }
        if self.syncing()
            && let Err(e) = st.pager.sync_data()
        {
            self.poison(format!("fsync after deferred superblock write failed: {}", e.message));
            return Err(e);
        }
        if self.syncing() {
            pgarbor_common::iocounts::note(|c| {
                c.wal_syncs += 1;
            });
        }
        let (durable_after, cleared_pending) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let cur_after = self.current();
            meta.sync_after_compaction(&cur_after.pager, &cur_after.sb, cur_after.slot);
            let mut cleared = false;
            if meta.durable_pager_is(&st.pager) {
                if sb.commit_seq > meta.durable_sb.commit_seq { meta.durable_slot = slot; meta.durable_sb = sb; }
                if meta.pending_durable.is_some_and(|p| p.commit_seq <= sb.commit_seq) {
                    meta.pending_durable = None;
                    self.unlogged_deferred.store(false, Ordering::Release);
                    cleared = true;
                }
                self.has_pending.store(meta.pending_durable.is_some(), Ordering::Release);
            }
            (meta.durable_sb.commit_seq, cleared)
        };
        if cleared_pending
            && let Err(e) = crate::wal::reset_wal_locked(self, durable_after, true)
        {
            self.poison(format!("WAL reset after durable flush failed: {}", e.message));
        }
        Ok(durable_after)
    }
    pub(crate) fn flush_durable(&self) -> Result<()> {
        self.flush_durable_seq().map(|_| ())
    }
}

// CONTRACT: compile-time proof of the thread-safety requirements.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Container>();
    assert_send_sync::<Snapshot>();
    assert_send_sync::<crate::container::snapshot::TreeSnapshot>();
    assert_send_sync::<crate::pager::PageCache>();
    assert_send_sync::<Pager>();
};

// CONTRACT
/// Handle to an open container file.
#[derive(Clone, Debug)]
pub struct Container {
    pub(crate) inner: Arc<ContainerInner>,
}

impl Container {
    /// Create a new `.pga` at `path` on the real file system (error if it exists).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn create(path: impl AsRef<Path>, opts: &CreateOptions) -> Result<Container> {
        Container::create_with(Arc::new(OsVfs), path.as_ref(), opts)
    }

    /// Open an existing `.pga` on the real file system (runs recovery).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(path: impl AsRef<Path>, opts: &OpenOptions) -> Result<Container> {
        Container::open_with(Arc::new(OsVfs), path.as_ref(), opts)
    }

    /// Create through any `Vfs`. Steps: `recovery::initialize(vfs, path, opts)` (validates page
    /// size, creates + locks + writes slots + syncs file and dir), wrap the file in a `Pager`
    /// (`opts.cache_pages`), build `ContainerInner` (read_only false, sync/spill from opts,
    /// state = {pager, sb, slot 0}, empty PinTable, recovery report with `created = true`).
    /// Errors: existing path → 58P02 via `error::open_failed`; invalid page size → 22023
    /// `invalid page size <n>` (detail "Page size must be a power of two between 4096 and 65536.").
    pub fn create_with(vfs: Arc<dyn Vfs>, path: &Path, opts: &CreateOptions) -> Result<Container> {
        if opts.micro_wal && vfs.is_encrypted() { return Err(crate::wal::wal_enc_error()); }
        if opts.micro_wal { crate::wal::validate_wal_ring_bytes(opts.wal_ring_bytes)?; }
        let rec = crate::container::recovery::initialize(vfs.as_ref(), path, opts)?;
        let sb = rec.choice.superblock;
        let slot = rec.choice.slot;
        let pager = Arc::new(Pager::new(rec.file, path.to_path_buf(), sb.page_size, opts.cache_pages));
        let meta = DurabilityMeta::new(&pager, sb, slot);
        let c = Container {
            inner: Arc::new(ContainerInner {
                vfs, path: path.to_path_buf(), read_only: false, sync: opts.sync,
                cache_pages: opts.cache_pages, spill_threshold: opts.spill_threshold_bytes,
                state: RwLock::new(ContainerState { pager, sb, slot }),
                writer: Mutex::new(WriterState::new()), slot_sync: Mutex::new(()),
                meta: Mutex::new(meta), poison: Mutex::new(None), pins: PinTable::new(),
                recovery: rec.report, has_pending: AtomicBool::new(false),
                flush_requested: AtomicBool::new(false), wal: Mutex::new(None),
                wal_group: crate::wal::WalGroupCommit::new(),
                wal_sync_method: std::sync::atomic::AtomicU8::new(opts.wal_sync_method.to_u8()),
                wal_settings: crate::wal_config::AtomicWalSettings::default(),
                io_settings: crate::io_config::AtomicIoSettings::default(),
                wal_ring_bytes: opts.wal_ring_bytes,
                wal_page_generation: std::sync::atomic::AtomicU64::new(0),
                unlogged_deferred: AtomicBool::new(false), flush_waker: OnceLock::new(),
            }),
        };
        if opts.micro_wal { c.create_and_attach_wal(0)?; }
        Ok(c)
    }

    /// Return the active `wal_sync_method` configured for micro-WAL barriers.
    pub fn wal_sync_method(&self) -> WalSyncMethod {
        WalSyncMethod::from_u8(self.inner.wal_sync_method.load(Ordering::Acquire))
    }

    /// Update `wal_sync_method` live (including on any currently attached `PGAWAL02` ring).
    pub fn set_wal_sync_method(&self, method: WalSyncMethod) {
        self.inner.wal_sync_method.store(method.to_u8(), Ordering::Release);
        let mut wal = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(crate::wal::WalBackend::V2(ring)) = wal.as_mut() {
            ring.set_sync_method(method);
        }
    }

    /// Snapshot of WAL, file-descriptor, and page-integrity GUC settings.
    pub fn wal_settings(&self) -> crate::wal_config::WalSettings {
        self.inner.wal_settings.load()
    }

    /// Apply startup-only (`Postmaster`) WAL and file-handle limits.
    pub fn set_wal_postmaster_settings(&self, settings: crate::wal_config::WalPostmasterSettings) {
        self.inner.wal_settings.store_postmaster(settings);
    }

    /// Apply reloadable (`Superuser`) WAL and page-integrity settings.
    pub fn set_wal_superuser_settings(&self, settings: crate::wal_config::WalSuperuserSettings) {
        self.inner.wal_settings.store_superuser(settings);
    }

    /// Snapshot of async I/O, extension path, scan, and diagnostic GUC settings.
    pub fn io_settings(&self) -> crate::io_config::IoSettings {
        self.inner.io_settings.load()
    }

    /// Apply startup-only (`Postmaster` / `Backend`) I/O and catalog-lookup settings.
    pub fn set_io_postmaster_settings(&self, settings: crate::io_config::IoPostmasterSettings) {
        self.inner.io_settings.store_postmaster(settings);
    }

    /// Apply reloadable (`Sighup` / `Superuser` / `User`) I/O, scan, and diagnostic settings.
    pub fn set_io_reloadable_settings(&self, settings: crate::io_config::IoReloadableSettings) {
        self.inner.io_settings.store_reloadable(settings);
    }

    /// Open through any `Vfs`. Steps: `recovery::recover(vfs, path, opts)`; Pager over the file;
    /// build inner; then verification per `opts.verify`: `Roots` → if directory_root != NONE,
    /// read it through a fresh `Snapshot` and `btree::node::decode_node` it (any error fails the
    /// open); `Full` → `doctor::verify::verify_tree(&snapshot, directory_root, ..)` and fail with
    /// the first Error-severity issue as XX001 `database file "<path>" failed verification: <msg>`.
    /// Errors: missing file → 58P01; locked → 55006 (`error::locked`); format errors per
    /// `format::superblock::choose_slot`.
    pub fn open_with(vfs: Arc<dyn Vfs>, path: &Path, opts: &OpenOptions) -> Result<Container> {
        if opts.micro_wal && !opts.read_only {
            crate::wal::validate_wal_ring_bytes(opts.wal_ring_bytes)?;
        }
        let rec = crate::container::recovery::recover(vfs.as_ref(), path, opts)?;
        let sb = rec.choice.superblock;
        let slot = rec.choice.slot;
        let pager = Arc::new(Pager::new(rec.file, path.to_path_buf(), sb.page_size, opts.cache_pages));
        match opts.verify {
            VerifyLevel::None => {}
            VerifyLevel::Roots => {
                if !sb.directory_root.is_none() {
                    let snap = Snapshot::new(pager.clone(), sb, None);
                    let page = snap.pager().read_page(sb.directory_root)?;
                    crate::btree::node::decode_node(&page)?;
                }
            }
            VerifyLevel::Full => {
                let snap = Snapshot::new(pager.clone(), sb, None);
                let mut issues: Vec<Issue> = Vec::new();
                let mut seen = ReachSet::new(sb.page_count);
                crate::doctor::verify::verify_tree(&snap, sb.directory_root, "directory", &mut seen, &mut issues)?;
                if let Some(first) = issues.iter().find(|i| i.severity == IssueSeverity::Error) {
                    return Err(PgError::corruption(format!(
                        "database file \"{}\" failed verification: {}",
                        path.display(),
                        first.message
                    )));
                }
            }
        }
        let meta = DurabilityMeta::new(&pager, sb, slot);
        let c = Container {
            inner: Arc::new(ContainerInner {
                vfs, path: path.to_path_buf(), read_only: opts.read_only, sync: opts.sync,
                cache_pages: opts.cache_pages, spill_threshold: opts.spill_threshold_bytes,
                state: RwLock::new(ContainerState { pager, sb, slot }),
                writer: Mutex::new(WriterState::new()), slot_sync: Mutex::new(()),
                meta: Mutex::new(meta), poison: Mutex::new(None), pins: PinTable::new(),
                recovery: rec.report, has_pending: AtomicBool::new(false),
                flush_requested: AtomicBool::new(false), wal: Mutex::new(None),
                wal_group: crate::wal::WalGroupCommit::new(),
                wal_sync_method: std::sync::atomic::AtomicU8::new(opts.wal_sync_method.to_u8()),
                wal_settings: crate::wal_config::AtomicWalSettings::default(),
                io_settings: crate::io_config::AtomicIoSettings::default(),
                wal_ring_bytes: opts.wal_ring_bytes,
                wal_page_generation: std::sync::atomic::AtomicU64::new(0),
                unlogged_deferred: AtomicBool::new(false), flush_waker: OnceLock::new(),
            }),
        };
        let wal_path = crate::wal::wal_path_for(path);
        let wal_exists = if !c.vfs().supports_wal_sidecar() && !opts.micro_wal && opts.read_only {
            false
        } else {
            c.vfs().exists(&wal_path).map_err(|e| error::open_failed(&wal_path, &e))?
        };
        let is_encrypted = c.vfs().is_encrypted()
            || (sb.feature_flags & crate::format::consts::FEATURE_ENCRYPTED_PAGES) != 0;
        if (wal_exists || opts.micro_wal) && is_encrypted {
            return Err(crate::wal::wal_enc_error());
        }
        if wal_exists || (opts.micro_wal && !opts.read_only) {
            let page_gen = crate::wal::read_directory_page_generation(&c.snapshot())?;
            if wal_exists {
                if opts.read_only {
                    let file = c.vfs().open(&wal_path, crate::io::OpenMode::ReadOnly)
                        .map_err(|e| error::open_failed(&wal_path, &e))?;
                    let report = crate::wal::read_valid_frames(file.as_ref(), &wal_path, &sb, page_gen)?;
                    if !report.frames.is_empty() {
                        return Err(PgError::new(
                            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(
                                "cannot open database \"{}\" read-only: micro-WAL \"{}\" contains {} un-checkpointed frame(s); open read-write first to checkpoint",
                                path.display(), wal_path.display(), report.frames.len()
                            ),
                        ));
                    }
                } else {
                    let magic = {
                        let f = c.vfs().open(&wal_path, crate::io::OpenMode::ReadOnly)
                            .map_err(|e| error::open_failed(&wal_path, &e))?;
                        crate::wal::peek_wal_magic(f.as_ref(), &wal_path)?
                    };
                    match magic {
                        crate::wal::WAL_MAGIC => {
                            let (mut wal, _rep) = crate::wal::MicroWal::open(
                                Arc::clone(c.vfs()), &wal_path, &sb, page_gen, opts.sync,
                            )?;
                            wal.checkpoint_into(&c, page_gen)?;
                            drop(wal);
                            match c.vfs().remove_file(&wal_path) {
                                Ok(()) => {}
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => return Err(PgError::io(&format!("could not remove file \"{}\"", wal_path.display()), &e)),
                            }
                            if opts.sync == SyncMode::Full {
                                let dir = crate::io::parent_dir(&wal_path);
                                c.vfs().sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
                            }
                            if opts.micro_wal {
                                let page_gen_after = crate::wal::read_directory_page_generation(&c.snapshot())?;
                                c.create_and_attach_wal(page_gen_after)?;
                            }
                        }
                        crate::wal::WAL_V2_MAGIC => {
                            let (mut ring, _rep) = crate::wal::WalRing::open(
                                Arc::clone(c.vfs()), &wal_path, &sb, page_gen, opts.sync, opts.wal_sync_method,
                            )?;
                            ring.checkpoint_into(&c, page_gen)?;
                            let page_gen_after = crate::wal::read_directory_page_generation(&c.snapshot())?;
                            if opts.micro_wal {
                                if page_gen_after != page_gen {
                                    ring.reset(c.commit_seq(), page_gen_after)?;
                                }
                                c.attach_wal_ring(ring, page_gen_after);
                            } else {
                                drop(ring);
                                match c.vfs().remove_file(&wal_path) {
                                    Ok(()) => {}
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(e) => return Err(PgError::io(&format!("could not remove file \"{}\"", wal_path.display()), &e)),
                                }
                                if opts.sync == SyncMode::Full {
                                    let dir = crate::io::parent_dir(&wal_path);
                                    c.vfs().sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
                                }
                            }
                        }
                        _ => return Err(error::corrupt("micro-WAL header has bad magic")),
                    }
                }
            } else {
                c.create_and_attach_wal(page_gen)?;
            }
        } else if !opts.read_only && !opts.micro_wal && c.vfs().supports_wal_sidecar() {
            // Best-effort cleanup of an orphan `<path>.wal.tmp` left by a crash during MicroWal::create.
            let wal_tmp = crate::wal::wal_tmp_path_for(path);
            if c.vfs().remove_file(&wal_tmp).is_ok() && opts.sync == SyncMode::Full {
                let dir = crate::io::parent_dir(&wal_tmp);
                let _ = c.vfs().sync_dir(&dir);
            }
        }
        Ok(c)
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }
    /// Absolute host path of the file; `None` for a database that is not a host file (in memory).
    pub fn host_path(&self) -> Option<std::path::PathBuf> {
        self.inner.vfs.host_path(&self.inner.path)
    }
    pub fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.inner.vfs
    }
    pub fn is_read_only(&self) -> bool {
        self.inner.read_only
    }
    /// Whether commits run `sync_data` (`SyncMode::Full`).
    pub fn is_syncing(&self) -> bool {
        self.inner.syncing()
    }
    pub fn superblock(&self) -> Superblock {
        self.inner.current().sb
    }
    /// Latest durable (acknowledged) commit.
    pub fn commit_seq(&self) -> CommitSeq {
        self.inner.current().sb.commit_seq
    }
    /// Position of the latest durable commit, in bytes of commit records: each commit writes exactly one
    /// record, a superblock slot (amendment storage-wal-positions). It grows with every commit, never
    /// goes back, and is the same after the file is closed and opened again.
    pub fn commit_position(&self) -> u64 {
        self.commit_seq().0.saturating_mul(SUPERBLOCK_SLOT_SIZE as u64)
    }
    pub fn db_uuid(&self) -> DatabaseUuid {
        self.inner.current().sb.db_uuid
    }
    pub fn page_size(&self) -> u32 {
        self.inner.current().sb.page_size
    }
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.inner.recovery
    }
    pub fn is_poisoned(&self) -> bool {
        self.inner.poison_reason().is_some()
    }
    pub fn poison_reason(&self) -> Option<String> {
        self.inner.poison_reason()
    }
    pub fn pins(&self) -> &PinTable {
        &self.inner.pins
    }
    pub fn pager_stats(&self) -> Result<PagerStats> {
        self.inner.current().pager.stats()
    }

    /// Snapshot of the latest durable commit (pinned while alive). Never blocks on the writer.
    pub fn snapshot(&self) -> Snapshot {
        let st = self.inner.current();
        let pin = self.inner.pins.pin(st.sb.commit_seq);
        Snapshot::new(st.pager, st.sb, Some(pin))
    }

    /// Start the single write transaction (blocks while another is active). Errors: poisoned →
    /// 58030 `error::poisoned`; read-only → 25006 `error::read_only`.
    pub fn begin_write(&self) -> Result<WriteTxn<'_>> {
        WriteTxn::begin(&self.inner)
    }

    /// Flush any deferred commits (`WriteTxn::commit_deferred`) durably to disk using the strict
    /// `sync_data` -> `write_slot` -> `sync_data` barrier. Safe to call when nothing is pending.
    pub fn flush_durable(&self) -> Result<()> {
        self.inner.flush_durable()
    }

    /// Flush deferred commits durably and return the resulting durable `CommitSeq`.
    pub fn flush_durable_seq(&self) -> Result<CommitSeq> {
        self.inner.flush_durable_seq()
    }

    /// Whether in-memory deferred commits are awaiting [`Container::flush_durable`].
    pub fn has_pending_durable(&self) -> bool {
        self.inner.has_pending.load(Ordering::Acquire)
    }

    /// Whether unlogged deferred commits (`synchronous_commit=off`) are awaiting flush.
    pub fn has_unlogged_deferred(&self) -> bool {
        self.inner.unlogged_deferred.load(Ordering::Acquire)
    }

    /// Register a non-blocking callback invoked when buffered deferred pages pass
    /// `DEFERRED_WAKE_BYTES`. Only the first call takes effect.
    pub fn set_flush_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.inner.flush_waker.set(waker);
    }

    /// Rewrite the file with only live pages (STORE-16). See `gc::compact::compact`.
    pub fn compact(&self, resolver: &dyn RootResolver, opts: &CompactOptions) -> Result<CompactReport> {
        self.detach_and_unlink_wal()?;
        let rep = crate::gc::compact::compact(&self.inner, resolver, opts)?;
        let _dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        let st = self.inner.current();
        let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.sync_after_compaction(&st.pager, &st.sb, st.slot);
        self.inner.has_pending.store(meta.pending_durable.is_some(), Ordering::Release);
        Ok(rep)
    }

    /// Verify the current snapshot (doctor). See `doctor::verify::verify_container`.
    pub fn verify(&self, resolver: &dyn RootResolver, level: VerifyLevel) -> Result<DoctorReport> {
        crate::doctor::verify::verify_container(self, resolver, level)
    }

    /// Space accounting for the current snapshot (`inspect --space`).
    pub fn space_report(&self, resolver: &dyn RootResolver) -> Result<SpaceReport> {
        crate::doctor::space::space_report(&self.snapshot(), resolver)
    }

    /// Drop this handle. Flushes any deferred commits first if writable and not poisoned.
    /// The file lock is released when the last clone AND the last snapshot of the current file
    /// generation are dropped (snapshots keep the Pager, which owns the locked file handle).
    pub fn close(self) -> Result<()> {
        let res = self.flush_durable();
        drop(self);
        res
    }
}

#[cfg(test)]
#[path = "handle_tests.rs"]
mod tests;
