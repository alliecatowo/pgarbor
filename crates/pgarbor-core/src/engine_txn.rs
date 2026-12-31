use super::*;

impl Engine {
    /// Assemble an engine around an already opened container + manager (used by create/open and
    /// by tests).
    pub fn from_parts(container: Container, branches: BranchManager, options: EngineOptions) -> Engine {
        let path = container.path().to_path_buf();
        let has_history_reclaim =
            (container.superblock().feature_flags & pgarbor_storage::format::FEATURE_HISTORY_RECLAIM) != 0;
        Engine {
            container,
            branches,
            options,
            path,
            locks: LockManager::new(),
            announcements: Default::default(),
            speculative: Default::default(),
            storage_changes: Default::default(),
            stats: Default::default(),
            dead_entry_marks: Default::default(),
            pending_lists: Default::default(),
            exported: Default::default(),
            sessions: SessionRegistry::new(),
            sequences: SequenceStore::new(),
            alloc: IdAllocator::new(),
            ssi: SsiTracker::new(),
            marks: RowMarks::default(),
            next_txn: AtomicU64::new(FIRST_TXN_ID),
            attribute_version: AtomicU64::new(0),
            oldest_xid: FIRST_TXN_ID,
            aborted: crate::aborted::AbortedXids::new(),
            prepared: Default::default(),
            group_commit: crate::group_commit::GroupCommit::new(),
            reclaim: pgarbor_storage::gc::ReclaimCoordinator::new(),
            has_history_reclaim: AtomicBool::new(has_history_reclaim),
            pre_reclaim_cutoff: AtomicU64::new(if has_history_reclaim { 0 } else { u64::MAX }),
            has_session_sync_override: AtomicBool::new(false),
            session_sync_commit: std::sync::RwLock::new(std::collections::HashMap::new()),
            has_session_commit_tuning: AtomicBool::new(false),
            session_commit_tuning: std::sync::RwLock::new(std::collections::HashMap::new()),
            branch_cache: std::sync::RwLock::new(None),
            last_flushed_checkpoint: AtomicU64::new(0),
            database_users_wait_ms: AtomicU64::new(crate::txn::DATABASE_USERS_WAIT.as_millis() as u64),
            logical_change_log: crate::logical_changes::LogicalChangeLog::new(),
            logical_slots: crate::logical_slots::LogicalSlotManager::new(),
            walsenders: crate::walsender::WalsenderRegistry::new(),
            logical_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            logical_committed: std::sync::Mutex::new(std::collections::HashMap::new()),
            logical_flush_mu: std::sync::Mutex::new(()),
            logical_wake: LogicalWake::new(),
            checkpointer: Checkpointer::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Create a new `.pga`: `Container::create_with(vfs, path, &CreateOptions{page_size, db_uuid,
    /// sync, cache_pages, ..})` (vfs = `options.vfs` or `OsVfs`), then
    /// `BranchManager::new(c).initialize(&options.initial_branch)`. Errors: exists → 58P02.
    pub fn create(path: &Path, options: &EngineOptions) -> Result<Arc<Engine>> {
        let vfs = Self::vfs_of(options);
        let copts = pgarbor_storage::CreateOptions {
            page_size: options.page_size, db_uuid: options.db_uuid, sync: options.sync,
            cache_pages: options.cache_pages, micro_wal: options.micro_wal,
            wal_sync_method: options.wal_sync_method, wal_ring_bytes: options.wal_ring_bytes,
            ..Default::default()
        };
        let container = Container::create_with(vfs, path, &copts)?;
        let branches = BranchManager::new(container.clone());
        branches.initialize(&options.initial_branch)?;
        // The new file starts its transaction ids where `initdb` leaves them.
        branches.write(|dir, _| {
            directory::store_next_xid(dir, FRESH_NEXT_XID)?;
            directory::store_oldest_xid(dir, FRESH_OLDEST_XID)
        })?;
        let mut engine = Engine::from_parts(container, branches, options.clone());
        engine.next_txn = AtomicU64::new(FRESH_NEXT_XID);
        engine.oldest_xid = FRESH_OLDEST_XID;
        let engine = Arc::new(engine);
        engine.checkpointer.start(engine.container.clone());
        Ok(engine)
    }

    fn vfs_of(options: &EngineOptions) -> Arc<dyn Vfs> {
        options.vfs.clone().unwrap_or_else(|| {
            #[cfg(not(target_arch = "wasm32"))]
            {
                Arc::new(OsVfs)
            }
            // wasm32 has no OS file system: the default VFS is memory-only.
            #[cfg(target_arch = "wasm32")]
            {
                Arc::new(MemVfs::new())
            }
        })
    }

    /// Open an existing `.pga`: `Container::open_with(vfs, path, &OpenOptions{read_only, sync,
    /// cache_pages, verify, ..})`, then `BranchManager::open(c)` (initializes an empty directory
    /// left by a crashed create when writable). Errors: missing → 58P01; locked → 55006.
    pub fn open(path: &Path, options: &EngineOptions) -> Result<Arc<Engine>> {
        let vfs = Self::vfs_of(options);
        let oopts = pgarbor_storage::OpenOptions {
            read_only: options.read_only, sync: options.sync,
            cache_pages: options.cache_pages, verify: options.verify,
            micro_wal: options.micro_wal,
            wal_sync_method: options.wal_sync_method, wal_ring_bytes: options.wal_ring_bytes,
            ..Default::default()
        };
        let container = Container::open_with(vfs, path, &oopts)?;
        Self::recover_or_attach_wal(&container, path, options)?;
        let branches = BranchManager::open(container.clone())?;
        // C6: if a recorded file identity differs on a writable open (e.g. after a live `cp`),
        // run a full verification before serving writes.
        if !options.read_only {
            let snap = container.snapshot();
            let recorded = directory::file_identity(&snap.directory())?.map(|r| r.identity());
            let current = snap.pager().file().identity().ok();
            drop(snap);
            if pgarbor_storage::gc::check_file_identity_change(recorded, current) {
                let doc = branches.verify(pgarbor_storage::VerifyLevel::Full)?;
                if let Some(first) = doc.errors().next() {
                    return Err(PgError::corruption(format!(
                        "database file \"{}\" failed verification after identity change: {}",
                        path.display(),
                        first.message
                    )));
                }
            }
        }
        let next_xid = directory::next_xid(&container.snapshot().directory())?;
        let mut engine = Engine::from_parts(container, branches, options.clone());
        engine.next_txn = AtomicU64::new(next_xid.unwrap_or(FIRST_TXN_ID).max(FIRST_TXN_ID));
        engine.oldest_xid = directory::oldest_xid(&engine.container.snapshot().directory())?.unwrap_or(FIRST_TXN_ID);
        engine.restore_prepared()?;
        let engine = Arc::new(engine);
        engine.checkpointer.start(engine.container.clone());
        Ok(engine)
    }

    /// Clean shutdown: refuse new sessions (`closed = true`), stop the background checkpointer,
    /// `sequences.flush_all(self)` (skipped for read-only engines), and flush any deferred
    /// superblock commits. Does not wait for sessions; dropping the last `Arc` releases the file.
    pub fn close(&self) -> Result<()> {
        // Idempotent: only the first call flushes.
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.checkpointer.stop();
        if self.is_read_only() {
            return Ok(());
        }
        let seq_res = self.sequences.flush_all(self);
        if seq_res.is_ok() {
            let wal_res = self.container.detach_and_unlink_wal();
            seq_res?;
            wal_res
        } else {
            let _ = self.container.flush_durable();
            seq_res
        }
    }

    /// Real background checkpointer `(pid, start_unix_ms)` while running (file-backed writable
    /// containers on non-wasm32 targets only).
    pub fn checkpointer_info(&self) -> Option<(i32, u64)> {
        self.checkpointer.info()
    }

    /// Current session-level `synchronous_commit` setting (defaults to `On`).
    pub fn session_synchronous_commit(&self, id: SessionId) -> crate::durability::SynchronousCommit {
        if !self.has_session_sync_override.load(Ordering::Acquire) {
            return crate::durability::SynchronousCommit::On;
        }
        self.session_sync_commit
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
            .unwrap_or(crate::durability::SynchronousCommit::On)
    }

    /// Update the session-level `synchronous_commit` setting.
    pub fn set_session_synchronous_commit(&self, id: SessionId, mode: crate::durability::SynchronousCommit) {
        let mut map = self.session_sync_commit.write().unwrap_or_else(|e| e.into_inner());
        if mode == crate::durability::SynchronousCommit::On {
            map.remove(&id);
        } else {
            map.insert(id, mode);
        }
        self.has_session_sync_override.store(!map.is_empty(), Ordering::Release);
    }

    /// Remove any tracked `synchronous_commit` override when a session ends.
    pub fn clear_session_synchronous_commit(&self, id: SessionId) {
        if !self.has_session_sync_override.load(Ordering::Acquire) {
            return;
        }
        let mut map = self.session_sync_commit.write().unwrap_or_else(|e| e.into_inner());
        map.remove(&id);
        self.has_session_sync_override.store(!map.is_empty(), Ordering::Release);
    }

    /// Current session-level `commit_delay` / `commit_siblings` tuning (PG defaults when absent).
    pub fn session_commit_tuning(&self, id: SessionId) -> crate::group_commit::CommitTuning {
        if !self.has_session_commit_tuning.load(Ordering::Acquire) {
            return crate::group_commit::CommitTuning::default();
        }
        self.session_commit_tuning
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
            .unwrap_or_default()
    }

    /// Update the session-level `commit_delay` / `commit_siblings` tuning.
    pub fn set_session_commit_tuning(&self, id: SessionId, tuning: crate::group_commit::CommitTuning) {
        if tuning.delay_us == 0 {
            if !self.has_session_commit_tuning.load(Ordering::Acquire) {
                return;
            }
            let mut map = self.session_commit_tuning.write().unwrap_or_else(|e| e.into_inner());
            map.remove(&id);
            self.has_session_commit_tuning.store(!map.is_empty(), Ordering::Release);
            return;
        }
        let mut map = self.session_commit_tuning.write().unwrap_or_else(|e| e.into_inner());
        map.insert(id, tuning);
        self.has_session_commit_tuning.store(true, Ordering::Release);
    }

    /// Remove any tracked `commit_delay` / `commit_siblings` override when a session ends.
    pub fn clear_session_commit_tuning(&self, id: SessionId) {
        if !self.has_session_commit_tuning.load(Ordering::Acquire) {
            return;
        }
        let mut map = self.session_commit_tuning.write().unwrap_or_else(|e| e.into_inner());
        map.remove(&id);
        self.has_session_commit_tuning.store(!map.is_empty(), Ordering::Release);
    }

    /// Update live checkpointer / WAL-writer / bgwriter SIGHUP settings.
    pub fn set_checkpointer_settings(&self, settings: crate::checkpointer_config::CheckpointerSettings) {
        self.checkpointer.set_settings(settings);
    }

    /// Current live checkpointer / WAL-writer / bgwriter SIGHUP settings.
    pub fn checkpointer_settings(&self) -> crate::checkpointer_config::CheckpointerSettings {
        self.checkpointer.settings()
    }

    /// Install or clear the server log sink used by the background checkpointer.
    pub fn set_checkpointer_log_sink(&self, sink: Option<crate::checkpointer_config::CheckpointerLogSink>) {
        self.checkpointer.set_log_sink(sink);
    }

    /// Override the `CountOtherDBBackends` busy-wait timeout (tests only; production keeps PG's 5s default).
    #[doc(hidden)]
    pub fn set_database_users_wait(&self, wait: std::time::Duration) {
        let ms = wait.as_millis().min(u64::MAX as u128) as u64;
        self.database_users_wait_ms.store(ms, Ordering::Relaxed);
    }

    /// Current `CountOtherDBBackends` busy-wait timeout.
    #[doc(hidden)]
    pub fn database_users_wait(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.database_users_wait_ms.load(Ordering::Relaxed))
    }

    /// Flush deferred commits if a `CHECKPOINT` statement incremented `stats.server().checkpoints`,
    /// and publish any newly committed in-executor logical change records.
    pub fn flush_checkpoint_if_needed(&self) -> Result<()> {
        let cur = self.stats.server().checkpoints() as u64;
        let last = self.last_flushed_checkpoint.load(Ordering::Acquire);
        if cur != last {
            self.container.flush_durable()?;
            self.last_flushed_checkpoint.store(cur, Ordering::Release);
        }
        if self.has_logical_slots() {
            self.flush_logical_committed_checked()?;
            self.prune_logical_change_log();
        }
        Ok(())
    }

    /// Evict logical change records at or before each active slot's `restart_lsn`,
    /// or all records for scopes with no non-invalidated slots.
    pub fn prune_logical_change_log(&self) -> usize {
        let mut evicted = 0usize;
        for (branch, database) in self.logical_change_log.scopes() {
            let cutoff = self.logical_slots.min_restart_lsn(branch, database).unwrap_or(u64::MAX);
            evicted = evicted.saturating_add(self.logical_change_log.truncate_before(branch, database, cutoff));
        }
        evicted
    }

    pub(super) fn invalidate_logical_branch(&self, branch: BranchId, cause: crate::logical_slots::SlotInvalidationCause) {
        if !self.logical_slots.invalidate_branch(branch, cause, &self.logical_change_log).is_empty() {
            self.logical_wake.notify_all();
        }
    }

    /// Shared per-engine logical change log used by executor capture and walsenders.
    pub fn logical_change_log(&self) -> &crate::logical_changes::LogicalChangeLog { &self.logical_change_log }
    pub fn logical_slots(&self) -> &crate::logical_slots::LogicalSlotManager { &self.logical_slots }
    pub fn walsenders(&self) -> &crate::walsender::WalsenderRegistry { &self.walsenders }
    pub fn has_logical_slots(&self) -> bool { self.logical_slots.has_slots() }
    pub fn logical_wake_seq(&self) -> u64 { self.logical_wake.seq() }
    pub fn notify_logical_waiters(&self) { self.logical_wake.notify_all(); }

    /// Wait up to `timeout` for a logical commit or shutdown notification.
    pub fn wait_for_logical_event(&self, seen_seq: u64, timeout: std::time::Duration) -> u64 {
        self.logical_wake.wait(seen_seq, timeout)
    }

    /// Record an in-executor logical change event for transaction `xid`.
    /// No-op when zero logical slots exist.
    pub fn record_logical_change(
        &self,
        _session_id: SessionId,
        branch: BranchId,
        database: Oid,
        xid: u64,
        relation: Option<crate::logical_changes::LogicalRelation>,
        kind: crate::logical_changes::LogicalChangeKind,
    ) {
        if !self.has_logical_slots() {
            return;
        }
        let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(xid).or_insert_with(|| PendingLogicalTxn {
            xid,
            recorder: crate::logical_changes::LogicalChangeRecorder::new(
                crate::logical_changes::WalLevel::Logical,
                branch,
                database,
                xid,
            ),
        });
        use crate::logical_changes::LogicalChangeKind as Lck;
        match kind {
            Lck::Insert { rel_id, new_tuple } => entry.recorder.record_insert(relation, rel_id, new_tuple),
            Lck::Update { rel_id, old_key, old_tuple, new_tuple } => {
                entry.recorder.record_update(relation, rel_id, old_key, old_tuple, new_tuple)
            }
            Lck::Delete { rel_id, old_key, old_tuple } => entry.recorder.record_delete(relation, rel_id, old_key, old_tuple),
            Lck::Truncate { rel_ids, cascade, restart_identity } => {
                entry.recorder.record_truncate(relation.into_iter().collect(), rel_ids, cascade, restart_identity)
            }
            Lck::Relation(rel) => { entry.recorder.record_relation(rel); }
            Lck::Message { transactional, prefix, content } => entry.recorder.record_message(transactional, prefix, content),
            Lck::Origin(meta) => entry.recorder.set_origin(Some(meta)),
        }
    }

    /// Discard buffered logical changes for an aborted transaction.
    pub fn discard_logical_txn(&self, xid: u64) {
        self.logical_pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
        self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid);
    }

    /// Record an explicitly committed transaction id and its real commit sequence for logical log flushing.
    pub fn record_logical_committed(&self, xid: u64, commit_seq: pgarbor_common::CommitSeq) {
        if !self.has_logical_slots() { self.discard_logical_txn(xid); return; }
        let pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.contains_key(&xid) { self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); return; }
        let mut c = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
        let eff = c.get(&xid).map_or(commit_seq, |&(r, _)| r); c.insert(xid, (eff, true));
    }
    /// Seal and append all buffered logical transactions that have durably committed,
    /// and discard any that rolled back. Safe to call repeatedly (idempotent).
    pub fn flush_logical_committed(&self) { let _ = self.flush_logical_committed_checked(); }
    pub(crate) fn flush_logical_committed_checked(&self) -> Result<()> {
        let _flush_guard = self.logical_flush_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut ready: Vec<(PendingLogicalTxn, pgarbor_common::CommitSeq)> = Vec::new();
        {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_empty() { return Ok(()); }
            let mut explicit = self.logical_committed.lock().unwrap_or_else(|e| e.into_inner());
            let aborted_xids: Vec<u64> = pending.keys().copied().filter(|&x| self.aborted.contains(x)).collect();
            for xid in aborted_xids { pending.remove(&xid); explicit.remove(&xid); }
            explicit.retain(|x, _| pending.contains_key(x));
            let min_inflight = explicit.values().filter(|&&(_, done)| !done).map(|&(s, _)| s).min();
            let mut committed_xids: Vec<_> = pending.keys().copied().filter_map(|x| {
                let &(seq, true) = explicit.get(&x)? else { return None; }; min_inflight.is_none_or(|m| seq < m).then_some((seq, x))
            }).collect();
            drop(explicit); committed_xids.sort_unstable();
            for (seq, xid) in committed_xids { if let Some(entry) = pending.remove(&xid) { ready.push((entry, seq)); } }
        }
        if ready.is_empty() { return Ok(()); }
        let commit_time_us = crate::logical_changes::unix_ms_to_pg_us(now_unix_ms());
        let (mut appended, mut first_err, mut retry) = (false, None, Vec::new());
        for (entry, seq) in ready {
            let xid = entry.xid;
            let Some(record) = entry.recorder.clone().finish_commit(seq, commit_time_us) else {
                self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); continue;
            };
            match self.logical_change_log.append(record) {
                Ok(_) => { appended = true; self.logical_committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&xid); }
                Err(e) => { retry.push(entry); if first_err.is_none() { first_err = Some(e); } }
            }
        }
        if !retry.is_empty() {
            let mut pending = self.logical_pending.lock().unwrap_or_else(|e| e.into_inner());
            for entry in retry { pending.entry(entry.xid).or_insert(entry); }
        }
        if appended { self.prune_logical_change_log(); self.logical_wake.notify_all(); }
        first_err.map_or(Ok(()), Err)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn options(&self) -> &EngineOptions {
        &self.options
    }
    pub fn container(&self) -> &Container {
        &self.container
    }
    /// Return the active `wal_sync_method` used for micro-WAL durability barriers.
    pub fn wal_sync_method(&self) -> pgarbor_storage::WalSyncMethod {
        self.container.wal_sync_method()
    }
    /// Update `wal_sync_method` live on the container and any attached `PGAWAL02` ring.
    pub fn set_wal_sync_method(&self, method: pgarbor_storage::WalSyncMethod) {
        self.container.set_wal_sync_method(method);
    }
    /// Snapshot of WAL, file-descriptor, and page-integrity GUC settings.
    pub fn wal_settings(&self) -> pgarbor_storage::WalSettings {
        self.container.wal_settings()
    }
    /// Apply startup-only (`Postmaster`) WAL and file-handle limits.
    pub fn set_wal_postmaster_settings(&self, settings: pgarbor_storage::WalPostmasterSettings) {
        self.container.set_wal_postmaster_settings(settings);
    }
    /// Apply reloadable (`Superuser`) WAL and page-integrity settings.
    pub fn set_wal_superuser_settings(&self, settings: pgarbor_storage::WalSuperuserSettings) {
        self.container.set_wal_superuser_settings(settings);
    }
    /// Snapshot of async I/O, extension path, scan, and diagnostic GUC settings.
    pub fn io_settings(&self) -> pgarbor_storage::IoSettings {
        self.container.io_settings()
    }
    /// Apply startup-only (`Postmaster` / `Backend`) I/O and catalog-lookup settings.
    pub fn set_io_postmaster_settings(&self, settings: pgarbor_storage::IoPostmasterSettings) {
        self.container.set_io_postmaster_settings(settings);
    }
    /// Apply reloadable (`Sighup` / `Superuser` / `User`) I/O, scan, and diagnostic settings.
    pub fn set_io_reloadable_settings(&self, settings: pgarbor_storage::IoReloadableSettings) {
        self.container.set_io_reloadable_settings(settings);
    }
    pub fn branches(&self) -> &BranchManager {
        &self.branches
    }
    pub fn stats(&self) -> &pgarbor_common::relstats::StatsStore {
        &self.stats
    }
    /// Snapshot of group-commit batching counters.
    pub fn group_commit_stats(&self) -> crate::group_commit::GroupCommitStats {
        self.group_commit.stats()
    }
    pub fn locks(&self) -> &LockManager {
        &self.locks
    }
    pub fn sessions(&self) -> &SessionRegistry {
        &self.sessions
    }
    pub fn sequences(&self) -> &SequenceStore {
        &self.sequences
    }
    pub fn ids(&self) -> &IdAllocator {
        &self.alloc
    }
    /// Who deleted, replaced or locked stored row versions.
    pub fn row_marks(&self) -> &RowMarks {
        &self.marks
    }
    pub fn ssi(&self) -> &SsiTracker {
        &self.ssi
    }
    pub fn is_read_only(&self) -> bool {
        self.options.read_only || self.container.is_read_only()
    }
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    /// The oldest transaction id of the file: what a new database's `datfrozenxid` is, and the id
    /// before which the commit log says nothing (PG `oldestClogXid`).
    pub fn oldest_xid(&self) -> u64 {
        self.oldest_xid
    }

    /// A new version for attributes of a composite type (PG `GetNextAttributeVersion`): above `above`, the
    /// durable end of the commit log and every version this file gave out, committed or not.
    pub fn next_attribute_version(&self, above: u64) -> Result<u64> {
        // No count of versions gets this far: it was written into the catalog by hand (PG `elog`).
        if above > i64::MAX as u64 {
            return Err(PgError::internal("version of attribute is not increasing"));
        }
        let stored = match self.attribute_version.load(Ordering::SeqCst) {
            0 => directory::attribute_version(&self.container.snapshot().directory())?.unwrap_or(0),
            _ => 0,
        };
        let floor = stored.max(above).max(self.container.commit_position());
        let next = |last: u64| last.max(floor) + 1;
        let last = self.attribute_version.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| Some(next(last)));
        Ok(next(last.unwrap_or_else(|last| last)))
    }

    /// Before a commit ends: keep the versions given out from being given again after a crash.
    pub(crate) fn store_attribute_version(&self, dir: &mut dyn pgarbor_common::KvWrite) -> Result<()> {
        match self.attribute_version.load(Ordering::SeqCst) {
            0 => Ok(()),
            last => directory::raise_attribute_version(dir, last),
        }
    }

    /// Next in-process transaction id.
    pub fn next_txn_id(&self) -> TxnId {
        TxnId(self.next_txn.fetch_add(1, Ordering::SeqCst))
    }
    /// The id `next_txn_id` would hand out next (PG `ReadNextFullTransactionId`); nothing is allocated.
    pub fn peek_next_txn_id(&self) -> u64 {
        self.next_txn.load(Ordering::SeqCst)
    }

    fn load_branch_record_cached(&self, snapshot: &Snapshot, branch: &BranchId) -> Result<BranchRecord> {
        let seq = snapshot.commit_seq();
        if let Some((cached_seq, rec)) = self.branch_cache.read().unwrap_or_else(|e| e.into_inner()).as_ref()
            && *cached_seq == seq
            && rec.id == *branch
        {
            return Ok(rec.clone());
        }
        let dir = snapshot.directory();
        let record = match directory::load_record(&dir, branch)? {
            Some(r) => r,
            None => return Err(pgarbor_branches::error::branch_id_not_found(branch)),
        };
        if let Ok(mut slot) = self.branch_cache.try_write() {
            let replace = slot.as_ref().is_none_or(|(cached_seq, _)| seq >= *cached_seq);
            if replace {
                *slot = Some((seq, record.clone()));
            }
        }
        Ok(record)
    }

    /// Branch metadata `(name, generation)` for `Txn::prepare` without opening database `TreeSnapshot`s.
    pub(crate) fn branch_info(&self, branch: &BranchId, database: Oid) -> Result<(String, u64)> {
        let snapshot = self.container.snapshot();
        let record = self.load_branch_record_cached(&snapshot, branch)?;
        if !record.is_active() {
            return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
        }
        if record.database_root(database).is_none() {
            return Err(error::database_not_in_branch(database, &record.name));
        }
        Ok((record.name, record.generation))
    }

    /// Latest committed head of one database of a branch (module docs).
    pub fn enable_history_reclaim(&self) {
        if !self.has_history_reclaim.swap(true, Ordering::SeqCst) {
            let cutoff = self.container.commit_seq().0.saturating_add(1);
            self.pre_reclaim_cutoff.store(cutoff, Ordering::SeqCst);
        }
    }

    pub fn has_active_pre_reclaim_snapshot(&self) -> bool {
        let cutoff = self.pre_reclaim_cutoff.load(Ordering::SeqCst);
        if cutoff == 0 {
            return false;
        }
        if cutoff == u64::MAX {
            // Concurrent `enable_history_reclaim` has flipped the flag but not stored `cutoff` yet.
            return self.container.pins().oldest().is_some();
        }
        if self.container.pins().oldest().is_some_and(|oldest| oldest.0 < cutoff) {
            return true;
        }
        // All pre-reclaim snapshots have exited; drop the fence so future snapshots at `cutoff - 1`
        // (with RootPinGuards) do not spuriously skip reclaim.
        let _ = self.pre_reclaim_cutoff.compare_exchange(cutoff, 0, Ordering::SeqCst, Ordering::SeqCst);
        false
    }

    /// When `FEATURE_HISTORY_RECLAIM` is active (or any reclaim operation has started), atomically
    /// reads the snapshot and pins its `PageId` roots under
    /// [`pgarbor_storage::gc::ReclaimCoordinator`] (C1). While hole punching is impossible,
    /// skips the global `reclaim.gate` mutex, `fstat()`, and root-pin allocation.
    pub fn branch_head(&self, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        if !self.has_history_reclaim.load(Ordering::SeqCst) {
            let snapshot = self.container.snapshot();
            return self.branch_head_on(snapshot, branch, database);
        }
        self.branch_head_pinned(branch, database)
    }

    /// [`Engine::branch_head`] reusing an already-acquired `Snapshot` when reclaim pinning is inactive.
    pub(crate) fn branch_head_on(&self, snapshot: Snapshot, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        if !self.has_history_reclaim.load(Ordering::SeqCst) {
            let has_flag = (snapshot.superblock().feature_flags
                & pgarbor_storage::format::FEATURE_HISTORY_RECLAIM)
                != 0;
            if has_flag {
                self.enable_history_reclaim();
            } else {
                let record = self.load_branch_record_cached(&snapshot, branch)?;
                if !record.is_active() {
                    return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
                }
                let root = record
                    .database_root(database)
                    .ok_or_else(|| error::database_not_in_branch(database, &record.name))?;
                let tree = snapshot.tree(root)?;
                let shared = match record.database_root(SHARED_DATABASE_OID) {
                    Some(shared_root) if database != SHARED_DATABASE_OID => Some(snapshot.tree(shared_root)?),
                    _ => None,
                };
                if !self.has_history_reclaim.load(Ordering::SeqCst) {
                    return Ok(BranchHead { snapshot, record, tree, shared, pin: None });
                }
            }
        }
        self.branch_head_pinned(branch, database)
    }

    fn branch_head_pinned(&self, branch: &BranchId, database: Oid) -> Result<BranchHead> {
        let extract = |snapshot: &Snapshot| -> Result<(BranchRecord, TreeSnapshot, Option<TreeSnapshot>)> {
            let dir = snapshot.directory();
            let record = match directory::load_record(&dir, branch)? {
                Some(r) => r,
                None => return Err(pgarbor_branches::error::branch_id_not_found(branch)),
            };
            if !record.is_active() {
                return Err(pgarbor_branches::error::branch_deleted(&record.name, &record.id));
            }
            let root = record
                .database_root(database)
                .ok_or_else(|| error::database_not_in_branch(database, &record.name))?;
            let tree = snapshot.tree(root)?;
            let shared = match record.database_root(SHARED_DATABASE_OID) {
                Some(shared_root) if database != SHARED_DATABASE_OID => Some(snapshot.tree(shared_root)?),
                _ => None,
            };
            Ok((record, tree, shared))
        };
        let (snapshot, pin, (record, tree, shared)) = self.reclaim.read_and_pin(&self.container, |snapshot| {
            let (record, tree, shared) = extract(snapshot)?;
            let roots = record.database_root_ids();
            Ok((roots, (record, tree, shared)))
        })?;
        Ok(BranchHead { snapshot, record, tree, shared, pin: Some(Arc::new(pin)) })
    }

    /// Bind a new session: closed engine → FATAL 57P01 `terminating connection due to
    /// administrator command`; resolve `req.branch` (active only); v1: `req.database_oid` must have
    /// a root in the branch (`database_not_in_branch`); `sessions.register(..)`.
    pub fn attach_session(self: &Arc<Self>, req: &SessionRequest) -> Result<SessionHandle> {
        self.attach_session_avoiding(req, &[])
    }

    /// [`Engine::attach_session`] that gives the session a session number in `avoid_numbers` only
    /// when no other is free.
    pub fn attach_session_avoiding(self: &Arc<Self>, req: &SessionRequest, avoid_numbers: &[i32]) -> Result<SessionHandle> {
        if self.is_closed() {
            return Err(error::terminated_by_administrator());
        }
        let rec = self.branches.get(&req.branch)?;
        if rec.database_root(req.database_oid).is_none() {
            return Err(error::database_not_in_branch(req.database_oid, &rec.name));
        }
        let shared = self.sessions.register(rec.id, &rec.name, req, self.options.max_sessions, avoid_numbers, now_unix_ms())?;
        if !req.internal {
            // The counts of a session are those of its database on its branch.
            pgarbor_common::relstats::TxnStats::new(Arc::clone(&self.stats), (rec.id, req.database_oid))
                .server()
                .session_started((rec.id, req.database_oid), shared.id.0);
        }
        let handle = SessionHandle { engine: Arc::clone(self), shared };
        // Registration waits out a drop of the database: look again (PG `InitPostgres`). Dropping
        // the handle unregisters the session.
        if self.branches.get(&BranchRef::Id(rec.id))?.database_root(req.database_oid).is_none() {
            return Err(PgError::new(SqlState::INVALID_CATALOG_NAME, format!("database \"{}\" does not exist", req.database_name))
                .with_detail("It seems to have just been dropped or renamed.")
                .with_severity(Severity::Fatal));
        }
        Ok(handle)
    }
}
