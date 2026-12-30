use super::*;

impl Txn {
    /// Start a transaction for `session` (called by `Engine::begin`).
    /// - `id = engine.next_txn_id()`; `head = engine.branch_head(session.branch, session.database_oid)`
    ///   (branch deleted → `pgarbor_branches::error::branch_deleted`), keep `generation` and name;
    ///   do NOT keep the head's snapshot (snapshots are taken by `begin_statement`).
    /// - read-only engine forces `read_only = true`.
    /// - session activity: `xact_start_us = now`, `txn = Some(id)`, `backend_xid = None`.
    /// - register `session_txn` for deadlock reports happens lazily in the lock manager.
    pub fn begin(engine: Arc<Engine>, session: Arc<SessionShared>, opts: &TxnOptions) -> Result<Txn> {
        let txn = Txn::prepare(engine, session, opts)?;
        txn.start_running();
        Ok(txn)
    }

    /// Let other sessions see this transaction as the one its session is in.
    pub(crate) fn start_running(&self) {
        self.session.update_activity(|a| {
            a.xact_start_us = Some(self.started_unix_us);
            a.txn = Some(self.id);
            a.backend_xid = None;
            a.xid_commit_seq = None;
            a.wait = None;
        });
        let cursors = Arc::clone(&self.cursors);
        *self.session.running() = Some(crate::session::Running { txn: self.id, snapshot: None, cursors });
    }

    /// The end of [`Txn::start_running`]. It comes before the locks go, so that whoever waits for this
    /// transaction either sees it over or is woken by the release of its locks.
    pub(crate) fn stop_running(&self) {
        let mut running = self.session.running();
        if running.as_ref().is_some_and(|r| r.txn == self.id) {
            *running = None;
        }
    }

    /// Tell other sessions which snapshot this transaction reads under. The oldest one counts while
    /// a cursor may still use it.
    pub(super) fn publish_snapshot(&self) {
        let mut running = self.session.running();
        let Some(running) = running.as_mut().filter(|r| r.txn == self.id) else { return };
        let suspended = self.cursors.load(std::sync::atomic::Ordering::SeqCst) > 0;
        if suspended && running.snapshot.is_some() {
            return;
        }
        running.snapshot = self.snapshot.as_ref().filter(|_| !self.snapshot_hidden).map(|s| crate::session::HeldSnapshot {
            commit_seq: s.commit_seq,
            xmin: self.xid_snapshot.as_ref().map_or(0, |x| x.xmin),
            whole_transaction: !self.isolation.uses_statement_snapshot(),
        });
    }

    pub(crate) fn prepare(engine: Arc<Engine>, session: Arc<SessionShared>, opts: &TxnOptions) -> Result<Txn> {
        let (branch_name, generation) = engine.branch_info(&session.branch, session.database_oid)?;
        let id = engine.next_txn_id();
        let now = now_unix_us();
        let read_only = opts.read_only || engine.is_read_only();
        let synchronous_commit = engine.session_synchronous_commit(session.id);
        let stats = pgarbor_common::relstats::TxnStats::new(Arc::clone(&engine.stats), (session.branch, session.database_oid));
        if !session.internal || session.autovacuum {
            stats.set_backend(session.id.0);
        }
        Ok(Txn {
            stats,
            engine,
            branch: session.branch,
            branch_name,
            database: session.database_oid,
            session,
            id,
            generation,
            kind: opts.kind,
            isolation: opts.isolation,
            initial: opts.clone(),
            read_only,
            temp_writes: false,
            relation_locks_taken: 0,
            untracked_reads: false,
            deferrable: opts.deferrable,
            synchronous_commit,
            session_sync_change: None,
            state: TxnState::InProgress,
            snapshot: None,
            passing: false,
            pinned_snapshot: None,
            indexed_later: Default::default(),
            statements: 0,
            named_before_restart: None,
            catalog_written_in: None,
            parallel_ddl: false,
            database_ops: Vec::new(),
            detached_sequences: None,
            overlay: Overlay::new(),
            attempts: Default::default(),
            guarded: Vec::new(),
            snapshot_hidden: false,
            cursors: Default::default(),
            savepoints: Vec::new(),
            new_storage: Default::default(),
            features: 0,
            storage_changes: Vec::new(),
            dropped_temp: false,
            last_subxact: 0,
            held_keys: HashMap::new(),
            announced_keys: Default::default(),
            speculative: Vec::new(),
            speculative_count: 0,
            limits: WaitLimits::default(),
            wrote: false,
            xid: None,
            stable_latest_xid: std::sync::atomic::AtomicU64::new(0),
            xid_snapshot: None,
            versions: TxnVersions::default(),
            started_unix_us: now,
            exported_snapshots: 0,
            prepared_gid: None,
            finished: false,
            versions_finished: false,
        })
    }

    /// End this transaction and continue in a new one in place: `COMMIT` / `ROLLBACK` inside a
    /// procedure. `after_end` runs once the old transaction has ended (argument: it committed) and
    /// returns the new characteristics, or `None` to keep the old ones (`AND CHAIN`). The new
    /// transaction has its statement snapshot.
    pub fn end_and_restart(
        &mut self,
        commit: bool,
        after_end: &mut dyn FnMut(bool) -> Result<Option<TxnOptions>>,
    ) -> Result<()> {
        let chained = TxnOptions {
            kind: self.kind,
            isolation: self.isolation,
            read_only: self.read_only,
            deferrable: self.deferrable,
        };
        let mut next = Txn::prepare(Arc::clone(&self.engine), Arc::clone(&self.session), &chained)?;
        next.limits = self.limits;
        let old = std::mem::replace(self, next);
        let ended = if commit { old.commit().map(drop) } else { old.rollback() };
        self.start_running();
        let opts = after_end(commit && ended.is_ok());
        ended?;
        if let Some(opts) = opts? {
            self.initial = opts.clone();
            self.isolation = opts.isolation;
            self.read_only = opts.read_only || self.engine.is_read_only();
            self.deferrable = opts.deferrable;
        }
        self.begin_statement()
    }

    /// Forget a snapshot nothing has used; the next [`Txn::begin_statement`] takes another.
    pub fn release_snapshot(&mut self) {
        self.snapshot = None;
        self.publish_snapshot();
    }

    /// From now on nobody waits for this transaction's snapshot: what it does gives the same result
    /// whatever another session's index build leaves behind (PG `PROC_IN_SAFE_IC`).
    pub fn hide_snapshot(&mut self) {
        self.snapshot_hidden = true;
        self.publish_snapshot();
    }

    /// Wait for the transactions that hold a lock on one of `relids` which conflicts with `mode`, without
    /// keeping out new ones (PG `WaitForLockersMultiple`). This transaction gives up its snapshot, so
    /// that nobody waits for it meanwhile; the next [`Txn::begin_statement`] takes another.
    pub fn wait_for_lockers(&mut self, relids: &[RelId], mode: LockMode) -> Result<()> {
        self.release_snapshot();
        let mut holders = Vec::new();
        for &relid in relids {
            let tag = LockTag::Relation { branch: self.branch, database: self.database, relid };
            holders.extend(self.engine.locks().conflicting_transactions(self.session.id, &tag, mode)?);
        }
        for (session, txn) in holders {
            self.wait_for_transaction(session, txn)?;
        }
        Ok(())
    }

    /// [`Txn::wait_for_readers_as_of`]. Gives up this transaction's snapshot like [`Txn::wait_for_lockers`].
    pub fn wait_for_older_snapshots(&mut self, limit: CommitSeq) -> Result<()> {
        self.release_snapshot();
        self.wait_for_readers_as_of(limit)
    }

    /// Wait for the transactions of this database that read under a snapshot as old as `limit` (PG
    /// `WaitForOlderSnapshots`).
    pub fn wait_for_readers_as_of(&mut self, limit: CommitSeq) -> Result<()> {
        let readers: Vec<_> = self
            .engine
            .sessions()
            .on_branch(&self.branch, Some(self.session.id))
            .into_iter()
            .filter(|s| s.database_oid == self.database)
            .filter_map(|s| s.transaction_reading_as_of(limit).map(|txn| (s, txn)))
            .collect();
        for (session, txn) in readers {
            // It may have finished with the snapshot while the ones before it were waited for.
            if session.transaction_reading_as_of(limit) == Some(txn) {
                self.wait_for_transaction(session.id, txn)?;
            }
        }
        Ok(())
    }

    fn wait_for_transaction(&mut self, session: SessionId, txn: TxnId) -> Result<()> {
        let holder = self.engine.sessions().get(session).or_else(|| self.engine.prepared.session(session));
        let Some(holder) = holder else { return Ok(()) };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().wait_for_transaction(&self.session, scope, &holder, txn, &self.limits)
    }

    /// Store (`None`: delete) `key` at commit, if the keys of `unchanged` are committed then as this
    /// transaction's snapshot has them; otherwise leave it. No lock is taken, nothing waits, and this
    /// transaction does not read the write itself.
    pub fn write_if_unchanged(&mut self, key: &[u8], value: Option<&[u8]>, unchanged: &[&[u8]]) -> Result<()> {
        self.check_not_failed()?;
        self.check_writable("this command")?;
        if self.snapshot.is_none() || !self.savepoints.is_empty() {
            return Err(error::internal("a guarded write needs a snapshot and no savepoint"));
        }
        self.guarded.push(GuardedWrite {
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
            unchanged: unchanged.iter().map(|k| k.to_vec()).collect(), base: None });
        self.wrote = true;
        self.request_xid();
        Ok(())
    }

    /// The keys in `[lower, upper)` whose committed value in this transaction's snapshot is not the one
    /// `since` has.
    pub fn changed_keys(&self, since: &TxnSnapshot, lower: &[u8], upper: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
        let now = self.snapshot.as_ref().ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        pgarbor_branches::changed_keys(&since.tree, &now.tree, lower, upper)
    }

    pub fn id(&self) -> TxnId {
        self.id
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }
    pub fn session(&self) -> &Arc<SessionShared> {
        &self.session
    }
    pub fn branch(&self) -> BranchId {
        self.branch
    }
    pub fn branch_name(&self) -> &str {
        &self.branch_name
    }
    /// Add the data tree of database `oid` when this transaction commits.
    // CONTRACT
    pub fn create_database(&mut self, oid: Oid, source: DatabaseSource) -> Result<()> {
        self.prevent_in_subtransaction("CREATE DATABASE")?;
        if let DatabaseSource::Copy(template) = source {
            // Closed until this transaction ends, so that the copy holds no later write.
            let name = self.close_database(template).first().map(|s| s.database_name.clone());
            let (sessions, prepared) = self.wait_for_database_users(template)?;
            if sessions + prepared > 0 {
                self.reopen_database(template);
                let message = match name {
                    Some(name) => format!("source database \"{name}\" is being accessed by other users"),
                    None => "source database is being accessed by other users".to_string(),
                };
                return Err(database_in_use(message, sessions, prepared));
            }
        }
        self.database_ops.push(DatabaseOp::Create { oid, source });
        Ok(())
    }

    /// Remove the data tree of database `oid` when this transaction commits. `force` terminates
    /// the other sessions connected to it.
    // CONTRACT
    pub fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> {
        self.prevent_in_subtransaction("DROP DATABASE")?;
        // Closed before looking, so that nobody connects between this check and the commit.
        let others = self.close_database(oid);
        if force {
            // PG `TerminateOtherDBBackends`: nothing can end a prepared transaction.
            let prepared = self.prepared_in_database(oid);
            if prepared > 0 {
                self.reopen_database(oid);
                let message = format!("database \"{name}\" is being used by prepared transactions");
                return Err(database_in_use(message, 0, prepared));
            }
            self.engine.terminate_sessions(&others);
        }
        let (sessions, prepared) = self.wait_for_database_users(oid)?;
        if sessions + prepared > 0 {
            self.reopen_database(oid);
            let message = format!("database \"{name}\" is being accessed by other users");
            return Err(database_in_use(message, sessions, prepared));
        }
        self.database_ops.push(DatabaseOp::Drop { oid });
        Ok(())
    }

    /// Prepared transactions that have still to commit into database `oid`.
    fn prepared_in_database(&self, oid: Oid) -> usize {
        let here = |p: &crate::twophase::PreparedInfo| p.branch == self.branch && p.database == oid;
        self.engine.prepared_transactions().iter().filter(|p| here(p)).count()
    }

    /// PG `CountOtherDBBackends`: wait for the other sessions and prepared transactions of the closed database
    /// `oid` to end, stopping autovacuum workers. Returns how many of each are still there after the wait.
    fn wait_for_database_users(&self, oid: Oid) -> Result<(usize, usize)> {
        let started = std::time::Instant::now();
        loop {
            self.check_interrupts()?;
            let mut others = self.engine.sessions().on_branch(&self.branch, Some(self.session.id));
            // A terminated session outside a transaction can do nothing more, though an embedded one stays
            // listed until its owner drops it. Workers are waited for.
            others.retain(|s| {
                s.database_oid == oid && (s.autovacuum || !s.interrupts.is_terminating() || s.current_txn().is_some())
            });
            let prepared = self.prepared_in_database(oid);
            let wait = self.engine.database_users_wait();
            if others.is_empty() && prepared == 0 || started.elapsed() >= wait {
                return Ok((others.len(), prepared));
            }
            let workers: Vec<_> = others.into_iter().filter(|s| s.autovacuum).collect();
            self.engine.terminate_sessions(&workers);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// 55006 when another session stays connected to database `oid`, called `name`. The database admits no
    /// new session until this transaction ends.
    pub fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()> {
        self.close_database(oid);
        let (sessions, prepared) = self.wait_for_database_users(oid)?;
        if sessions + prepared == 0 {
            return Ok(());
        }
        self.reopen_database(oid);
        Err(database_in_use(format!("database \"{name}\" is being accessed by other users"), sessions, prepared))
    }

    /// The latest committed tree of another database of the branch, `None` for one without a tree (a
    /// compiled-in template).
    pub fn committed_database(&self, oid: Oid) -> Result<Option<TreeSnapshot>> {
        let head = self.engine.branch_head(&self.branch, self.database)?;
        head.record.database_root(oid).map(|root| head.snapshot.tree(root)).transpose()
    }

    /// Authenticated roles of the other sessions connected to database `oid` (who a forced drop would terminate).
    /// Closes the database to new sessions until this transaction ends, so the list stays complete.
    // CONTRACT
    pub fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid> {
        self.close_database(oid).iter().map(|s| s.authenticated_role).collect()
    }

    /// The queued database operations are not undone by `ROLLBACK TO`, so none is taken inside a
    /// savepoint (xact.c PreventInTransactionBlock).
    fn prevent_in_subtransaction(&self, command: &str) -> Result<()> {
        if self.savepoints.is_empty() {
            return Ok(());
        }
        Err(error::cannot_run_in_subtransaction(command))
    }

    fn close_database(&self, oid: Oid) -> Vec<Arc<SessionShared>> {
        self.engine.sessions().close_database(self.id, self.branch, oid, self.session.id)
    }

    /// Undo one `close_database`: a failed operation gives up only the gate it took itself, so those
    /// of the operations already queued stay closed.
    fn reopen_database(&self, oid: Oid) {
        self.engine.sessions().reopen_one(self.id, self.branch, oid);
    }

    /// The cumulative statistics as this transaction counts and sees them.
    pub fn stats(&self) -> &pgarbor_common::relstats::TxnStats {
        &self.stats
    }

    /// Borrowed range visitor over this transaction's snapshot merged with its overlay.
    pub fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: RangeVisitor<'_>,
    ) -> Result<()> {
        let snap = self.snapshot.as_ref().ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        if !self.untracked_reads {
            self.engine().ssi().on_read(self, lower, upper)?;
        }
        visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, f)
    }

    /// Borrowed range visitor as of `view` (or current txn view when `None`), stopping after at
    /// most `limit` pairs.
    pub fn visit_range_in(
        &self,
        view: Option<&crate::overlay::ReadView>,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        limit: usize,
        f: RangeVisitor<'_>,
    ) -> Result<()> {
        if limit == 0 || bounds_are_empty(lower, upper) {
            return Ok(());
        }
        let snap = match view {
            Some(view) => view.base.as_deref().or(self.snapshot.as_ref()),
            None => self.snapshot.as_ref(),
        }
        .ok_or_else(|| error::internal("no snapshot: begin_statement was not called"))?;
        if !self.untracked_reads {
            self.engine().ssi().on_read(self, lower, upper)?;
        }
        let overlay_clean = match view {
            None => self.overlay.is_empty(),
            Some(_) => self.overlay.writes == 0,
        };
        if overlay_clean {
            if limit == usize::MAX {
                return snap.base_visit_range(lower, upper, f);
            }
            let mut rem = limit;
            return snap.base_visit_range(lower, upper, &mut |k, v| {
                if !f(k, v)? {
                    return Ok(false);
                }
                rem -= 1;
                Ok(rem > 0)
            });
        }
        if view.is_none() {
            if limit == usize::MAX {
                return visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, f);
            }
            let mut rem = limit;
            return visit_snapshot_with_overlay(snap, &self.overlay, lower, upper, &mut |k, v| {
                if !f(k, v)? {
                    return Ok(false);
                }
                rem -= 1;
                Ok(rem > 0)
            });
        }
        if let Some(view) = view {
            let base = snap.base_scan(lower, upper)?;
            for (k, v) in self.overlay.view_scan(view, base, lower, upper, limit)? {
                if !f(&k, &v)? {
                    break;
                }
            }
        }
        Ok(())
    }
}
