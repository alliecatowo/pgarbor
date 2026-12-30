use super::*;

impl Txn {
    pub fn database(&self) -> Oid {
        self.database
    }
    pub fn kind(&self) -> TxnKind {
        self.kind
    }
    pub fn isolation(&self) -> IsolationLevel {
        self.isolation
    }
    /// The characteristics the transaction started with, before any `SET TRANSACTION`.
    pub fn initial_options(&self) -> TxnOptions {
        self.initial.clone()
    }
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }
    pub fn is_deferrable(&self) -> bool {
        self.deferrable
    }
    /// Effective `synchronous_commit` mode for this transaction.
    pub fn synchronous_commit(&self) -> crate::durability::SynchronousCommit { self.synchronous_commit }
    /// Set `synchronous_commit` for this transaction only (`SET LOCAL`).
    pub fn set_synchronous_commit(&mut self, mode: crate::durability::SynchronousCommit) { self.synchronous_commit = mode; }
    /// Set `synchronous_commit` for this transaction and promote it to the session on commit.
    pub fn set_session_synchronous_commit(&mut self, mode: crate::durability::SynchronousCommit) {
        self.synchronous_commit = mode;
        self.session_sync_change = Some(mode);
    }
    pub fn state(&self) -> TxnState { self.state }
    pub fn has_written(&self) -> bool { self.wrote }
    /// PG `GetTopTransactionIdIfAny()`: set once a write or an explicit xid request assigned one.
    pub fn xid(&self) -> Option<TxnId> { self.xid }
    /// PG `GetStableLatestTransactionId()`: cached once per transaction for `age(xid)`.
    pub fn stable_latest_xid(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let cur = self.stable_latest_xid.load(Relaxed);
        if cur != 0 { return cur; }
        let v = self.xid.map_or_else(|| self.engine.peek_next_txn_id(), |x| x.0);
        self.stable_latest_xid.compare_exchange(0, v, Relaxed, Relaxed).map(|_| v).unwrap_or_else(|p| p)
    }
    /// PG clog lookup for `txid_status`: whether the transaction `id` was rolled back.
    /// Whether a session or a prepared transaction is running under the id `id`.
    pub fn is_running_xid(&self, id: u64) -> bool {
        let mut found = false;
        self.engine.for_each_transaction_session(|s| {
            if !found && s.backend_xid().is_some_and(|x| x.0 == id) {
                found = true;
            }
        });
        found
    }
    pub fn was_rolled_back(&self, id: u64) -> bool {
        self.engine.aborted.contains(id)
    }
    /// Records the top-level id of a transaction that ends without a commit (PG `TransactionIdAbort`).
    pub(super) fn record_rolled_back(&self) {
        if let Some(xid) = self.xid {
            self.engine.aborted.record(xid.0); self.engine.discard_logical_txn(xid.0);
        }
    }
    /// PG `GetTopTransactionId()`: assign the top-level transaction id now, without a write.
    pub fn request_xid(&mut self) -> TxnId {
        if let Some(xid) = self.xid {
            return xid;
        }
        let engine = &self.engine;
        let mut xid = TxnId(0);
        // Allocate under the activity lock: a snapshot that reads a `next` past this id then
        // waits for the lock and finds the id running.
        self.session.update_activity(|a| {
            xid = engine.next_txn_id();
            a.backend_xid = Some(xid);
        });
        self.xid = Some(xid);
        xid
    }
    /// Whether a snapshot has been taken (PG FirstSnapshotSet).
    pub fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }
    pub fn snapshot(&self) -> Option<&TxnSnapshot> {
        self.snapshot.as_ref()
    }
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }
    /// Innermost savepoint's subxact id, or TOP.
    pub fn current_subxact(&self) -> SubXactId {
        self.savepoints.last().map(|s| s.subxact).unwrap_or(SubXactId::TOP)
    }
    pub fn limits(&self) -> WaitLimits {
        self.limits
    }
    /// Set by the session before each statement from `lock_timeout`, `deadlock_timeout`,
    /// `statement_timeout`.
    pub fn set_limits(&mut self, limits: WaitLimits) {
        self.limits = limits;
    }
    /// Mark the transaction failed (an error escaped a statement inside an explicit block). For an
    /// implicit transaction the caller rolls back instead.
    pub fn mark_failed(&mut self) {
        self.state = TxnState::Failed;
        // xact.c AbortTransaction releases every lock when the top-level transaction aborts, even
        // though the block stays open until ROLLBACK. With savepoints open only the failed
        // subtransaction's locks go (at ROLLBACK TO), so leave them alone.
        if self.savepoints.is_empty() {
            crate::ssi::finish_txn(self, false);
            self.finish_versions(None);
            self.stop_running();
            let _ = self.engine.locks().release_txn(self.session.id, self.id);
        }
    }
    /// Poll interrupts (cancel / terminate / statement_timeout) — executors call this in loops.
    pub fn check_interrupts(&self) -> Result<()> {
        self.session.interrupts.check()
    }
    /// 25P02 unless InProgress. Session layer calls this before every statement other than
    /// ROLLBACK / ROLLBACK TO / COMMIT.
    pub fn check_not_failed(&self) -> Result<()> {
        match self.state {
            TxnState::Failed => Err(error::in_failed_transaction()),
            _ => Ok(()),
        }
    }
    /// Allow (or stop allowing) key-value writes in a read-only transaction, for writes to a
    /// temporary relation. Returns the previous setting.
    pub fn set_temp_writes(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.temp_writes, on)
    }
    /// Read without counting as a reader (or count again), for a scan that looks at more than the query asks
    /// for: the caller reports what the query read (`TxnKv::note_read`). Returns the previous setting.
    pub fn set_untracked_reads(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.untracked_reads, on)
    }
    /// 25006 `cannot execute <command> in a read-only transaction` when read-only.
    pub fn check_writable(&self, command: &str) -> Result<()> {
        if self.read_only {
            return Err(error::read_only_transaction(command));
        }
        Ok(())
    }

    /// PG `pg_current_snapshot`: the transaction ids in flight when the data snapshot was taken.
    pub fn xid_snapshot(&self) -> XidSnapshot {
        self.xid_snapshot.clone().unwrap_or_else(|| self.current_xids(self.engine.container().snapshot().commit_seq()))
    }

    /// The head of the branch together with the ids in flight at it (PG `GetSnapshotData` takes both
    /// under `ProcArrayLock`). A commit that lands in between may have cleared its id already, so
    /// both are taken again. `between` is where the test commits.
    pub(super) fn paired_snapshot(&self, between: &mut dyn FnMut()) -> Result<(TxnSnapshot, XidSnapshot)> {
        loop {
            let head = fresh_head(self)?;
            let commit_seq = head.snapshot.commit_seq();
            between();
            let xids = self.current_xids(commit_seq);
            if self.engine.container().snapshot().commit_seq() == commit_seq {
                return Ok((
                    TxnSnapshot { tree: head.tree, shared: head.shared, commit_seq, later: None, pin: head.pin },
                    xids,
                ));
            }
        }
    }

    /// PG `RecentXmin`: the oldest transaction id in flight now, this one's included, or the next one to be
    /// assigned. New storage holds no row of an older transaction.
    pub fn recent_xmin(&self) -> u64 {
        self.current_xids(self.engine.container().snapshot().commit_seq()).xmin
    }

    /// Rows that transactions with a lower id deleted are gone for every session (PG
    /// `GetOldestNonRemovableTransactionId`). A temporary table has no other readers, and its rows are gone with
    /// the end of the transaction that deleted them.
    pub fn removable_before(&self, temporary: bool) -> u64 {
        let own = self.xid.map_or_else(|| self.engine.peek_next_txn_id(), |x| x.0);
        if temporary {
            return own;
        }
        self.needed_by_others(own.min(self.xid_snapshot().xmin))
    }

    /// [`Txn::removable_before`] for VACUUM, whose own snapshot holds nothing back (PG `PROC_IN_VACUUM`):
    /// transactions of other databases, which that snapshot counts, cost no table its room.
    pub fn vacuum_removable_before(&self, temporary: bool) -> u64 {
        if temporary {
            return self.removable_before(true);
        }
        // Read first: an importer is listed before the exporter it copies is dropped.
        let exported = self.engine.exported.horizon().unwrap_or(u64::MAX);
        self.needed_by_others(self.engine.peek_next_txn_id().min(exported))
    }

    fn needed_by_others(&self, mut newest: u64) -> u64 {
        let own_id = self.session.id;
        let branch = self.branch;
        let db = self.database;
        self.engine.for_each_transaction_session(|s| {
            // As PG `ComputeXidHorizons` passes over vacuums (`PROC_IN_VACUUM`): a worker that waits for one
            // table's lock keeps no dead rows of another.
            if s.id != own_id && s.branch == branch && s.database_oid == db && !s.autovacuum
                && let Some(xid) = s.oldest_needed_xid()
            {
                newest = newest.min(xid);
            }
        });
        newest
    }

    /// The entries of `index` of rows that transactions with a lower id deleted are marked: a scan passes over
    /// them ([`Txn::mark_dead_entries`]).
    pub fn dead_entries_marked_before(&self, index: Oid) -> u64 {
        let marks = self.engine.dead_entry_marks.lock().unwrap_or_else(|e| e.into_inner());
        marks.get(&(self.branch, self.database, index)).copied().unwrap_or(0)
    }

    /// A scan has seen every entry of `index` and marks those of rows that transactions before `xid` deleted
    /// (PG `_bt_killitems`). A mark is a hint: it takes effect at once, for every session, and is not stored.
    /// Returns whether that is later than the mark before it.
    pub fn mark_dead_entries(&self, index: Oid, xid: u64) -> bool {
        const LIMIT: usize = 1 << 16;
        let mut marks = self.engine.dead_entry_marks.lock().unwrap_or_else(|e| e.into_inner());
        if marks.len() >= LIMIT {
            marks.clear();
        }
        let mark = marks.entry((self.branch, self.database, index)).or_insert(0);
        let later = xid > *mark;
        *mark = xid.max(*mark);
        later
    }

    /// Read and change the pending list of GIN index `index`. It takes effect at once, for every session.
    pub fn pending_list<R>(&self, index: Oid, change: impl FnOnce(&mut crate::PendingList) -> R) -> R {
        let mut lists = self.engine.pending_lists.lock().unwrap_or_else(|e| e.into_inner());
        change(lists.entry((self.branch, self.database, index)).or_default())
    }

    /// The ids in flight for a reader of the data as of `seen`.
    fn current_xids(&self, seen: CommitSeq) -> XidSnapshot {
        let next = self.engine.peek_next_txn_id();
        let own_id = self.session.id;
        let mut others = Vec::new();
        self.engine.for_each_transaction_session(|s| {
            if s.id == own_id {
                return;
            }
            let (backend_xid, xid_commit_seq) = s.xid_state();
            // A commit publishes its head before it clears the id.
            let finished = xid_commit_seq.is_some_and(|seq| seq <= seen);
            if let Some(x) = backend_xid
                && !finished
                && x.0 < next
            {
                others.push(x.0);
            }
        });
        XidSnapshot::new(self.xid.map(|x| x.0), others, next)
    }

    /// Start of a statement that needs a snapshot: `check_not_failed`; RC/RU or no snapshot yet →
    /// fresh `engine.branch_head(..)` + generation guard → `snapshot = Some(TxnSnapshot{..})`;
    /// `statements += 1`. (Utility statements that need no snapshot — SET, SAVEPOINT, SHOW... —
    /// must not call this, so `SET TRANSACTION` stays legal after them.)
    pub fn begin_statement(&mut self) -> Result<()> {
        self.check_not_failed()?;
        self.end_passing_statement();
        if self.isolation.uses_statement_snapshot() || self.snapshot.is_none() {
            let mut xids = None;
            let mut take = || {
                let (snapshot, in_flight) = self.paired_snapshot(&mut || {})?;
                xids = Some(in_flight);
                Ok(snapshot)
            };
            // A statement's snapshot counts too: the statement may export it, and whoever imports it has to
            // know what changed since it was taken.
            self.engine.storage_changes.add_reader(self.id, CommitSeq(0));
            let snapshot = if self.isolation == IsolationLevel::Serializable {
                self.engine.ssi().begin(self, &mut take)?
            } else {
                take()?
            };
            self.engine.storage_changes.add_reader(self.id, snapshot.commit_seq);
            self.snapshot = Some(snapshot);
            self.xid_snapshot = xids;
            self.publish_snapshot();
        } else {
            self.renew_catalog()?;
        }
        self.versions.end_command()?;
        self.statements += 1;
        Ok(())
    }

    /// Read the catalog as of now beside the transaction's snapshot ([`crate::later`]).
    pub(super) fn renew_catalog(&mut self) -> Result<()> {
        let head = match fresh_head(self) {
            // The snapshot can still be read, only writing to such a branch is an error.
            Err(e) if e == error::branch_changed_under_transaction(&self.branch_name) => return Ok(()),
            head => head?,
        };
        let seq = head.snapshot.commit_seq();
        // Rows this transaction emptied or rewrote are its own: whatever its snapshot had of them is gone.
        let own: std::collections::BTreeMap<_, _> = (self.storage_changes.iter())
            .filter(|(_, _, change)| *change == crate::later::StorageChange::Emptied)
            .map(|(_, relid, change)| (*relid, change.clone()))
            .collect();
        let Some(snapshot) = self.snapshot.as_mut() else { return Ok(()) };
        if seq == snapshot.commit_seq {
            return Ok(());
        }
        // A commit shows its head before it records what it did to storage, so the same head can have more to tell.
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        if snapshot.later.as_ref().is_some_and(|l| l.commit_seq() == seq && *l.changed() == changed && *l.own() == own) {
            return Ok(());
        }
        snapshot.later = Some(Arc::new(LaterCatalog::new(head.tree, head.shared, seq, changed, own)));
        Ok(())
    }

    /// The transaction's snapshot with the catalog as of that snapshot too, if a statement may see a newer
    /// one: catalog tables read as tables show that.
    pub fn snapshot_with_catalog(&self) -> Option<TxnSnapshot> {
        let snapshot = self.snapshot.as_ref().filter(|s| s.later.is_some())?;
        Some(TxnSnapshot { later: None, ..snapshot.clone() })
    }

    /// `view` ([`Txn::snapshot_with_catalog`]) with what this transaction has written itself.
    pub fn with_own_writes<'a>(&'a self, view: &'a TxnSnapshot) -> OwnView<'a> {
        OwnView { view, overlay: &self.overlay }
    }

    /// Keep what `name` meant to a statement that is about to start again, or take it back.
    pub fn set_named_before_restart(&mut self, named: Option<(String, u32)>) {
        self.named_before_restart = named;
    }

    pub fn take_named_before_restart(&mut self) -> Option<(String, u32)> {
        self.named_before_restart.take()
    }

    /// Whether rows or COPY data of the running statement have reached the client. It cannot be run again
    /// then: it keeps the locks it gets and goes on, as PostgreSQL does.
    pub fn output_left(&self) -> bool {
        self.attempts.output_left
    }

    /// Returns what it was, to restore around a statement that can be run again by itself.
    pub fn set_output_left(&mut self, left: bool) -> bool {
        std::mem::replace(&mut self.attempts.output_left, left)
    }

    /// Whether the running statement has written catalog rows: then it goes on although another transaction
    /// committed a catalog version, where a statement that has written none starts again or fails.
    pub fn catalog_written_this_statement(&self) -> bool {
        self.catalog_written_in == Some(self.statements)
    }

    /// Record a catalog row written by the running statement (see [`Txn::catalog_written_this_statement`]).
    pub fn note_catalog_write(&mut self) {
        self.catalog_written_in = Some(self.statements);
    }

    /// Whether catalog writes share the catalog lock with other transactions.
    pub fn parallel_ddl(&self) -> bool {
        self.parallel_ddl
    }

    /// Returns the previous setting.
    pub fn set_parallel_ddl(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.parallel_ddl, on)
    }

    /// The value of `key` under this transaction's writes, as its snapshot has it.
    pub fn committed_value(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.snapshot.as_ref() {
            Some(snapshot) => snapshot.base_get(key),
            None => Ok(None),
        }
    }

    /// Whether this transaction has written `key`.
    pub fn has_written_key(&self, key: &[u8]) -> bool {
        self.overlay.get(key).is_some()
    }

    /// Whether what this statement knows of the catalog, by its version `keys`, and of truncated tables is
    /// still true. For transactions that keep their snapshot.
    /// Whether `relid` has the storage this statement's snapshot reads (no TRUNCATE or rewrite committed since).
    pub fn storage_matches_head(&self, relid: RelId) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else { return true };
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        match &snapshot.later {
            Some(later) => later.changed().get(&relid) == changed.get(&relid),
            None => !changed.contains_key(&relid),
        }
    }

    pub fn catalog_matches_head(&self, keys: &[&[u8]]) -> Result<bool> {
        let Some(snapshot) = self.snapshot.as_ref() else { return Ok(true) };
        let changed = self.engine.storage_changes.since(self.branch, self.database, snapshot.commit_seq);
        let same = match &snapshot.later {
            Some(later) => *later.changed() == changed,
            None => changed.is_empty(),
        };
        Ok(same && self.snapshot_matches_head(Some(keys))?)
    }

    /// Start of a statement that needs no transaction snapshot (PG `LOCK TABLE`): it reads what is committed
    /// now, whatever the isolation level. [`Txn::end_passing_statement`] ends it. A transaction that has
    /// its snapshot already goes on with it.
    pub fn begin_passing_statement(&mut self) -> Result<()> {
        if self.snapshot.is_some() && !self.passing {
            return self.begin_statement();
        }
        self.check_not_failed()?;
        let head = fresh_head(self)?;
        self.snapshot = Some(TxnSnapshot {
            tree: head.tree,
            shared: head.shared,
            commit_seq: head.snapshot.commit_seq(),
            later: None,
            pin: head.pin,
        });
        self.passing = true;
        self.versions.end_command()?;
        self.statements += 1;
        Ok(())
    }

    /// The statement [`Txn::begin_passing_statement`] started is over: the transaction has no snapshot
    /// again, so the next statement takes it and `SET TRANSACTION` stays allowed.
    pub fn end_passing_statement(&mut self) {
        if std::mem::take(&mut self.passing) {
            self.snapshot = None;
        }
    }

    /// Keep the current data snapshot across restarts of this statement. PostgreSQL takes a utility
    /// statement's snapshot before the statement locks anything, so a lock wait must not move it.
    /// The first pin wins until [`Txn::unpin_snapshot`].
    pub fn pin_snapshot(&mut self) {
        if self.pinned_snapshot.is_none() {
            self.pinned_snapshot = self.snapshot.clone();
        }
    }

    /// Swap the pinned and the current data snapshot (call again to swap back). False without both.
    pub fn exchange_pinned_snapshot(&mut self) -> bool {
        match (self.snapshot.as_mut(), self.pinned_snapshot.as_mut()) {
            (Some(current), Some(pinned)) => {
                std::mem::swap(current, pinned);
                true
            }
            _ => false,
        }
    }

    pub fn unpin_snapshot(&mut self) {
        self.pinned_snapshot = None;
    }

    /// `SET TRANSACTION ISOLATION LEVEL` (variable.c check_transaction_isolation): same level → Ok;
    /// inside a savepoint → `error::isolation_in_subtransaction`; snapshot already taken →
    /// `error::isolation_after_query`; else set.
    pub fn set_isolation(&mut self, level: IsolationLevel) -> Result<()> {
        if level == self.isolation {
            return Ok(());
        }
        // variable.c checks FirstSnapshotSet before IsSubTransaction.
        if self.snapshot.is_some() {
            return Err(error::isolation_after_query());
        }
        if !self.savepoints.is_empty() {
            return Err(error::isolation_in_subtransaction());
        }
        self.isolation = level;
        Ok(())
    }

    /// `SET TRANSACTION READ ONLY|READ WRITE` (check_transaction_read_only): setting read-only is
    /// always allowed; read-write while currently read-only: inside a savepoint →
    /// `read_write_inside_read_only`, snapshot taken → `read_write_after_query`, read-only engine →
    /// 25006 `cannot set transaction read-write mode during recovery`-style: use
    /// `error::read_only_transaction("SET TRANSACTION READ WRITE")`; else set.
    pub fn set_read_only(&mut self, read_only: bool) -> Result<()> {
        if !read_only && self.read_only {
            if !self.savepoints.is_empty() {
                return Err(error::read_write_inside_read_only());
            }
            if self.snapshot.is_some() {
                return Err(error::read_write_after_query());
            }
            if self.engine.is_read_only() {
                return Err(error::read_only_transaction("SET TRANSACTION READ WRITE"));
            }
        }
        self.read_only = read_only;
        Ok(())
    }

    /// `SET TRANSACTION [NOT] DEFERRABLE` (check_transaction_deferrable): inside a savepoint →
    /// `deferrable_in_subtransaction`; snapshot taken → `deferrable_after_query`; else set
    /// (only matters for SERIALIZABLE READ ONLY, which waits for a safe snapshot; ssi.rs).
    pub fn set_deferrable(&mut self, deferrable: bool) -> Result<()> {
        if !self.savepoints.is_empty() {
            return Err(error::deferrable_in_subtransaction());
        }
        if self.snapshot.is_some() {
            return Err(error::deferrable_after_query());
        }
        self.deferrable = deferrable;
        Ok(())
    }
}
