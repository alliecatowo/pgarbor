use super::*;

impl Engine {
    /// Start a transaction in `session`.
    pub fn begin(self: &Arc<Self>, session: &SessionHandle, opts: &TxnOptions) -> Result<Txn> {
        Txn::begin(Arc::clone(self), Arc::clone(&session.shared), opts)
    }

    /// Create a branch, persisting the source's sequence state first (module docs).
    pub fn create_branch(&self, name: &str, source: &CreateSource, opts: &CreateOptions) -> Result<BranchRecord> {
        let source_ref: &BranchRef = match source {
            CreateSource::Branch(b) => b,
            CreateSource::Snapshot { branch, .. } => branch,
            CreateSource::ForkPoint(b) => b,
        };
        let flush = matches!(source, CreateSource::Branch(_)).then_some(source_ref);
        let flush: Vec<&BranchRef> = flush.into_iter().collect();
        let mut seqs = self.sequences.lock_entries();
        self.write_flushed(&mut seqs, &flush, |dir, ctx| ops::create(dir, ctx, name, source, opts))
    }

    /// One directory write that first stores the visible sequence state of the `flush` branches
    /// (see `sequence::store`), so whatever `f` copies or retires holds exactly what a reader
    /// sees. `seqs` is taken BEFORE the container writer. A failing `f` discards the whole write.
    fn write_flushed<T>(
        &self,
        seqs: &mut SeqEntries,
        flush: &[&BranchRef],
        f: impl FnOnce(&mut dyn KvWrite, &OpCtx) -> Result<T>,
    ) -> Result<T> {
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let mut flushed = Vec::new();
        for branch in flush {
            let dir = w.directory_root();
            let id = directory::resolve(&w.tree(dir), branch)?.id;
            SequenceStore::flush_branch(seqs, &mut w, &ctx, &id)?;
            flushed.push(id);
        }
        let dir = w.directory_root();
        let (value, new_dir) = {
            let mut t = w.tree(dir);
            let value = f(&mut t, &ctx)?;
            (value, t.root())
        };
        w.set_directory_root(new_dir);
        let committed = w.commit();
        // After a commit attempt the cached reservations can no longer be trusted.
        for id in &flushed {
            SequenceStore::forget_entries(seqs, id);
        }
        committed?;
        Ok(value)
    }

    /// Named snapshot of a branch head, including its visible sequence state.
    pub fn create_snapshot(&self, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
        let mut seqs = self.sequences.lock_entries();
        self.write_flushed(&mut seqs, &[branch], |dir, ctx| history::create_snapshot(dir, ctx, branch, label))
    }

    /// Store the visible sequence state of `branch` before its head is copied to another file.
    /// A nextval racing with the copy can only make the copy skip values, never repeat one.
    fn flush_for_copy(&self, branch: &BranchRef) -> Result<()> {
        if self.is_read_only() {
            return Ok(());
        }
        let mut seqs = self.sequences.lock_entries();
        let id = self.branches.get(branch)?.id;
        if !seqs.keys().any(|k| k.branch == id) {
            return Ok(());
        }
        self.write_flushed(&mut seqs, &[&BranchRef::Id(id)], |_, _| Ok(()))
    }

    /// Write a branch into a standalone file, keeping the source.
    pub fn export_branch(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        self.flush_for_copy(branch)?;
        self.branches.export(branch, dest, opts)
    }

    /// Detach a branch into a standalone file.
    pub fn detach_branch(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        self.flush_for_copy(branch)?;
        self.branches.detach(branch, dest, opts)
    }

    /// Other sessions on `rec`'s branch that are not already terminating.
    fn live_sessions_on(&self, rec: &BranchRecord, admin: &BranchAdminOptions) -> Vec<Arc<SessionShared>> {
        self.sessions.stop_autovacuum(&rec.id, None);
        self.sessions
            .on_branch(&rec.id, admin.caller)
            .into_iter()
            .filter(|s| !s.interrupts.is_terminating())
            .collect()
    }

    /// Non-forced: fail with 55006 when other live sessions exist.
    fn check_branch_idle(&self, rec: &BranchRecord, admin: &BranchAdminOptions) -> Result<Vec<Arc<SessionShared>>> {
        let others = self.live_sessions_on(rec, admin);
        if !others.is_empty() && !admin.force {
            return Err(error::branch_in_use(&rec.name, others.len()));
        }
        Ok(others)
    }

    /// Forced: terminate the sessions and wake their lock waits. Nothing waits for them.
    pub(crate) fn terminate_sessions(&self, sessions: &[Arc<SessionShared>]) {
        for s in sessions {
            s.interrupts.request_terminate();
            // A failed wake only delays the waiter noticing the flag until its next poll.
            let _ = self.locks.wake(s.id);
        }
    }

    fn forget_branch_caches(&self, seqs: &mut SeqEntries, id: &BranchId) {
        SequenceStore::forget_entries(seqs, id);
        self.alloc.forget_branch(id);
        self.marks.forget_branch(id);
    }

    /// Rename (module docs).
    pub fn rename_branch(&self, branch: &BranchRef, new_name: &str) -> Result<BranchRecord> {
        let rec = self.branches.rename(branch, new_name)?;
        for s in self.sessions.on_branch(&rec.id, None) {
            *s.branch_name.lock().unwrap_or_else(|e| e.into_inner()) = rec.name.clone();
        }
        Ok(rec)
    }

    /// Delete with session checks (module docs).
    pub fn delete_branch(&self, branch: &BranchRef, opts: &DeleteOptions, admin: &BranchAdminOptions) -> Result<BranchRecord> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        // Terminate only after the delete succeeded, so a refused delete (e.g. the default
        // branch) does not kill anyone; commits of those sessions fail the generation guard.
        let by_id = BranchRef::Id(rec.id);
        // The guard is held until the caches are gone, so no nextval sees a half-deleted state.
        let mut seqs = self.sequences.lock_entries();
        let tomb = self.write_flushed(&mut seqs, &[&by_id], |dir, ctx| ops::delete(dir, ctx, &by_id, opts))?;
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchDeleted);
        Ok(tomb)
    }

    /// Reset with session checks (module docs).
    pub fn reset_branch(
        &self,
        branch: &BranchRef,
        target: &ResetTarget,
        opts: &ResetOptions,
        admin: &BranchAdminOptions,
    ) -> Result<ResetReport> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        let by_id = BranchRef::Id(rec.id);
        // Flushed: this branch (for a recovery snapshot) and a live branch being reset to.
        let mut flush = vec![by_id.clone()];
        match target {
            ResetTarget::Branch(other) => flush.push(other.clone()),
            // A missing or deleted parent is reported by the reset itself.
            ResetTarget::Parent => {
                if let Some(parent) = rec.parent.map(BranchRef::Id).filter(|p| self.branches.get(p).is_ok()) {
                    flush.push(parent);
                }
            }
            ResetTarget::Snapshot(_) | ResetTarget::ForkPoint => {}
        }
        let flush: Vec<&BranchRef> = flush.iter().collect();
        let mut seqs = self.sequences.lock_entries();
        let report = self.write_flushed(&mut seqs, &flush, |dir, ctx| history::reset(dir, ctx, &by_id, target, opts))?;
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchReset);
        Ok(report)
    }

    /// Restore a retained deleted branch, then forget caches of that id.
    pub fn restore_branch(&self, id: &BranchId, new_name: Option<&str>) -> Result<BranchRecord> {
        let rec = self.branches.restore(id, new_name)?;
        self.forget_branch_caches(&mut self.sequences.lock_entries(), id);
        Ok(rec)
    }

    /// Purge tombstones (no session can be bound to a deleted branch, so no check is needed).
    pub fn purge_deleted(&self, filter: &PurgeFilter) -> Result<Vec<BranchId>> {
        let purged = self.branches.purge_deleted(filter)?;
        for &id in &purged {
            self.invalidate_logical_branch(id, crate::logical_slots::SlotInvalidationCause::BranchDeleted);
        }
        Ok(purged)
    }

    /// Compact the file (module docs). Excludes concurrent reclaim passes and invalidates any
    /// staged reclaim candidate set.
    pub fn compact(&self, opts: &CompactOptions) -> Result<CompactReport> {
        use pgarbor_storage::backup::{META_BACKUP_IDENTITY, SourceIdentity, WriterEntry, WriterId};
        let _maint = self.reclaim.lock_maintenance();
        self.reclaim.clear_candidates();
        let report = match self.branches.compact(opts) {
            Ok(r) => r,
            Err(e) => {
                if self.options.micro_wal && !self.is_read_only() && !self.container.has_wal() && !self.container.is_poisoned()
                    && let Ok(cur_gen) = pgarbor_storage::wal::read_directory_page_generation(&self.container.snapshot())
                {
                    let _ = self.container.create_and_attach_wal(cur_gen);
                }
                return Err(e);
            }
        };
        let snap = self.container.snapshot();
        let (db_uuid, file_id) = (snap.db_uuid(), snap.pager().file().identity().ok());
        drop(snap);
        // Bump Mfile_identity (if active), Mbackup_identity, and Mpage_generation with one counter.
        let (next_gen, _) = self.branches.write(|dir, ctx| {
            let mut ident = directory::file_identity(dir)?;
            let mut bkp = match dir.get(META_BACKUP_IDENTITY)? {
                Some(b) => serde_json::from_slice::<SourceIdentity>(&b).map_err(|e| pgarbor_storage::error::corrupt(format!("bad backup identity metadata: {e}")))?,
                None => SourceIdentity { db_uuid, page_generation: 0, writer_id: WriterId::ZERO, commit_seq: ctx.commit_seq.0, lineage: Vec::new() },
            };
            let repl_gen = match dir.get(b"Mpage_generation")? {
                Some(v) => u64::from_le_bytes(<[u8; 8]>::try_from(v.as_slice()).map_err(|_| PgError::corruption("malformed Mpage_generation"))?),
                None => 0,
            };
            let next_gen = ident.as_ref().map_or(0, |r| r.page_generation).max(bkp.page_generation).max(repl_gen)
                .checked_add(1).ok_or_else(|| PgError::internal("page generation counter overflow"))?;
            if let Some(ref mut id) = ident {
                id.page_generation = next_gen;
                if let Some((dev, ino)) = file_id { (id.dev, id.ino) = (dev, ino); }
                directory::store_file_identity(dir, id)?;
            }
            let w = WriterId::random();
            (bkp.db_uuid, bkp.page_generation, bkp.writer_id, bkp.commit_seq) = (db_uuid, next_gen, w, ctx.commit_seq.0);
            bkp.lineage = vec![WriterEntry { writer_id: w, start_commit_seq: ctx.commit_seq.0, end_commit_seq: ctx.commit_seq.0 }];
            dir.put(META_BACKUP_IDENTITY, &serde_json::to_vec(&bkp).map_err(|e| PgError::internal(format!("failed to encode backup identity: {e}")))?)?;
            dir.put(b"Mpage_generation", &next_gen.to_le_bytes())?; Ok(next_gen)
        })?;
        if self.options.micro_wal && !self.is_read_only() { self.container.create_and_attach_wal(next_gen)?; }
        Ok(report)
    }

    /// Coordinator for atomic root-carrying pins and online mark-and-sweep reclaim (C1/C5/C6).
    pub fn reclaim_coordinator(&self) -> &pgarbor_storage::gc::ReclaimCoordinator {
        &self.reclaim
    }

    /// Probe whether the underlying filesystem supports hole punching without touching live data.
    pub fn supports_punch_hole(&self) -> bool {
        pgarbor_storage::gc::probe_punch_hole(&self.container)
    }

    /// Record the current file's `(dev, ino)` identity and page generation in directory metadata.
    pub fn record_file_identity(&self) -> Result<history::FileIdentityRecord> {
        let mut w = self.container.begin_write()?;
        let (dev, ino) = self.container.snapshot().pager().file().identity()
            .map_err(|e| pgarbor_storage::error::read_failed(self.container.path(), &e))?;
        let dir = w.directory_root();
        let (rec, new_dir) = {
            let mut t = w.tree(dir);
            let prev_gen = pgarbor_storage::wal::read_page_generation_kv(&t)?;
            let rec = history::FileIdentityRecord { dev, ino, page_generation: prev_gen.max(1) };
            directory::store_file_identity(&mut t, &rec)?;
            (rec, t.root())
        };
        w.set_directory_root(new_dir);
        w.set_wal_page_generation(rec.page_generation);
        w.commit()?;
        Ok(rec)
    }

    /// Atomically snapshot a branch's current head into the `(branch, commit_seq)` history index,
    /// marking the file with `FEATURE_HISTORY_RECLAIM`.
    pub fn record_history_entry(&self, branch: &BranchId, clock_us: u64) -> Result<history::HistoryEntry> {
        self.enable_history_reclaim();
        let mut w = self.container.begin_write()?;
        let commit_seq = w.commit_seq();
        let dir = w.directory_root();
        let (entry, new_dir) = {
            let mut t = w.tree(dir);
            let rec = directory::load_record(&t, branch)?
                .ok_or_else(|| pgarbor_branches::error::branch_id_not_found(branch))?;
            if !rec.is_active() {
                return Err(pgarbor_branches::error::branch_deleted(&rec.name, &rec.id));
            }
            let entry = history::record_history_commit(
                &mut t,
                &rec.id,
                commit_seq,
                clock_us,
                rec.data_root,
                &rec.extra_databases,
            )?;
            (entry, t.root())
        };
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(entry)
    }

    /// Create a branch at a historical timestamp or LSN under the writer lock (so concurrent
    /// history trimming cannot race between lookup and branch creation).
    pub fn create_branch_at(
        &self,
        name: &str,
        source_branch: &BranchRef,
        target: &history::HistoryTarget,
        opts: &CreateOptions,
    ) -> Result<(BranchRecord, history::HistoryEntry)> {
        self.enable_history_reclaim();
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let dir = w.directory_root();
        let (res, new_dir) = {
            let mut t = w.tree(dir);
            let res = history::create_branch_at(&mut t, &ctx, name, source_branch, target, opts)?;
            (res, t.root())
        };
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        w.commit()?;
        Ok(res)
    }

    /// Reset a branch to a historical timestamp or LSN under the writer lock, keeping the old
    /// head when `opts.recovery_snapshot` is set.
    pub fn reset_branch_at(
        &self,
        branch: &BranchRef,
        target: &history::HistoryTarget,
        opts: &ResetOptions,
        admin: &BranchAdminOptions,
        clock_us: u64,
    ) -> Result<(ResetReport, history::HistoryEntry)> {
        let rec = self.branches.get(branch)?;
        let others = self.check_branch_idle(&rec, admin)?;
        let by_id = BranchRef::Id(rec.id);
        let mut seqs = self.sequences.lock_entries();
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        // Flush pending sequence state into the branch head before recording a recovery snapshot.
        SequenceStore::flush_branch(&seqs, &mut w, &ctx, &rec.id)?;
        let dir = w.directory_root();
        let (res, new_dir) = {
            let mut t = w.tree(dir);
            let res = history::reset_at(&mut t, &ctx, &by_id, target, opts, clock_us)?;
            (res, t.root())
        };
        self.enable_history_reclaim();
        w.require_feature(pgarbor_storage::format::FEATURE_HISTORY_RECLAIM);
        w.set_directory_root(new_dir);
        let committed = w.commit();
        if committed.is_err() {
            SequenceStore::forget_entries(&mut seqs, &rec.id);
            committed?;
        }
        self.terminate_sessions(&others);
        self.forget_branch_caches(&mut seqs, &rec.id);
        drop(seqs);
        self.invalidate_logical_branch(rec.id, crate::logical_slots::SlotInvalidationCause::BranchReset);
        Ok(res)
    }

    /// Apply retention policy (`history_window` 24h, `history_size` 1 GiB, strict 10-min floor).
    pub fn trim_history(
        &self,
        policy: &history::HistoryPolicy,
        now_us: u64,
        estimated_history_bytes: u64,
        disk_pressure: bool,
    ) -> Result<history::TrimHistoryReport> {
        let (rep, _) = self.branches.write(|dir, _| {
            history::trim_history(dir, policy, now_us, estimated_history_bytes, disk_pressure)
        })?;
        Ok(rep)
    }

    /// Emergency `history purge --before T` (bypasses the 10-minute floor with a warning).
    pub fn purge_history_before(
        &self,
        branch: Option<&BranchId>,
        before_time_us: u64,
        now_us: u64,
    ) -> Result<history::PurgeHistoryReport> {
        let (rep, _) = self.branches.write(|dir, _| {
            history::purge_history_before(dir, branch, before_time_us, now_us)
        })?;
        Ok(rep)
    }

    /// Run mark-and-sweep reclaim in report-only mode and verify candidates against `doctor`.
    pub fn reclaim_report(&self, now_us: u64) -> Result<pgarbor_storage::gc::ReclaimReport> {
        if self.container.has_pending_durable() {
            self.container.flush_durable()?;
        }
        self.enable_history_reclaim();
        let page_generation = directory::file_identity(&self.container.snapshot().directory())?
            .map_or(0, |r| r.page_generation);
        let cfg = pgarbor_storage::gc::ReclaimConfig {
            mode: pgarbor_storage::gc::ReclaimMode::ReportOnly,
            page_generation,
            ..Default::default()
        };
        pgarbor_storage::gc::reclaim_run(
            &self.container,
            &pgarbor_branches::BranchRootResolver,
            &self.reclaim,
            &cfg,
            now_us,
        )
    }

    /// Run mark-and-sweep reclaim in punch mode (enforces 10-min grace, file identity, page
    /// generation, `FEATURE_HISTORY_RECLAIM`, and mutual exclusion with `compact`).
    pub fn reclaim_punch(&self, now_us: u64) -> Result<pgarbor_storage::gc::ReclaimReport> {
        if self.container.has_pending_durable() {
            self.container.flush_durable()?;
        }
        self.enable_history_reclaim();
        if self.has_active_pre_reclaim_snapshot() {
            let sb = self.container.superblock();
            return Ok(pgarbor_storage::gc::ReclaimReport {
                mode: pgarbor_storage::gc::ReclaimMode::Punch,
                commit_seq: sb.commit_seq,
                page_count: sb.page_count,
                reachable_pages: 0,
                candidate_pages: 0,
                punched_pages: 0,
                punched_bytes: 0,
                grace_remaining_us: 0,
                punch_supported: true,
                skipped_reason: Some("pre-reclaim snapshot still active".to_string()),
                doctor_comparison: None,
                apparent_size_bytes: 0,
                apparent_size_warning: None,
            });
        }
        let page_generation = directory::file_identity(&self.container.snapshot().directory())?
            .map_or(0, |r| r.page_generation);
        let cfg = pgarbor_storage::gc::ReclaimConfig {
            mode: pgarbor_storage::gc::ReclaimMode::Punch,
            page_generation,
            ..Default::default()
        };
        pgarbor_storage::gc::reclaim_run(
            &self.container,
            &pgarbor_branches::BranchRootResolver,
            &self.reclaim,
            &cfg,
            now_us,
        )
    }

    /// `pg_cancel_backend(pid)`: request cancel + wake; false when no such session.
    pub fn cancel_backend(&self, pid: SessionId) -> Result<bool> {
        match self.sessions.get(pid) {
            Some(s) => {
                s.interrupts.request_cancel();
                let _ = self.locks.wake(pid);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Whether a session with this id is open.
    pub fn has_session(&self, pid: SessionId) -> bool {
        self.sessions.get(pid).is_some()
    }

    /// `pg_log_backend_memory_contexts(pid)`; false when no such session or live auxiliary process.
    pub fn request_memory_log(&self, pid: SessionId) -> bool {
        if self.sessions.get(pid).inspect(|s| s.interrupts.request_memory_log()).is_some() {
            return true;
        }
        self.checkpointer.info().is_some_and(|(cp_pid, _)| cp_pid == pid.0)
    }

    /// `pg_terminate_backend(pid)`: request terminate + wake; false when no such session.
    pub fn terminate_backend(&self, pid: SessionId) -> Result<bool> {
        match self.sessions.get(pid) {
            Some(s) => {
                s.interrupts.request_terminate();
                let _ = self.locks.wake(pid);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Wire CancelRequest (pid + secret): `sessions.cancel_with_key`, then `locks.wake` on success.
    pub fn cancel_request(&self, pid: i32, secret: &[u8]) -> Result<bool> {
        let ok = self.sessions.cancel_with_key(pid, secret)?;
        if ok {
            let _ = self.locks.wake(SessionId(pid));
        }
        Ok(ok)
    }
}
