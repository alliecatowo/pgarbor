//! Operational, streaming, invalidation, and query methods for [`LogicalSlotManager`].

use super::*;

impl LogicalSlotManager {
    /// Drop a logical replication slot (`DROP_REPLICATION_SLOT`), optionally scoped to `branch`.
    pub fn drop_slot_on_branch(
        &self,
        name: &str,
        requester: Option<SessionId>,
        branch: Option<BranchId>,
    ) -> Result<LogicalSlot> {
        let mut slots = self.lock();
        let Some(existing) = slots.get(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if let Some(b) = branch
            && existing.branch != b
        {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        }
        if let Some(pid) = existing.active_pid
            && requester.is_none_or(|r| r.0 != pid)
        {
            return Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("replication slot \"{name}\" is active for PID {pid}"),
            ));
        }
        let removed = slots
            .remove(name)
            .ok_or_else(|| PgError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist")))?;
        self.slot_count.store(slots.len(), Ordering::Release);
        Ok(removed)
    }

    /// Drop a logical replication slot (`DROP_REPLICATION_SLOT`).
    pub fn drop_slot(&self, name: &str, requester: Option<SessionId>) -> Result<LogicalSlot> {
        self.drop_slot_on_branch(name, requester, None)
    }

    /// Drop temporary slots owned by `session_id` (called on session disconnect).
    pub fn drop_temp_slots_for_session(&self, session_id: SessionId) -> Vec<String> {
        let mut slots = self.lock();
        let to_drop: Vec<String> = slots
            .iter()
            .filter(|(_, s)| s.temporary && s.owner_session == Some(session_id.0))
            .map(|(name, _)| name.clone())
            .collect();
        for name in &to_drop {
            slots.remove(name);
        }
        self.slot_count.store(slots.len(), Ordering::Release);
        let now = now_unix_ms();
        for slot in slots.values_mut() {
            if slot.active_pid == Some(session_id.0) {
                slot.active_pid = None;
                if !slot.is_invalidated() {
                    slot.inactive_since_ms = Some(now);
                }
            }
        }
        to_drop
    }

    /// Begin streaming from a logical replication slot (`START_REPLICATION SLOT ... LOGICAL`).
    ///
    /// Marks the slot active for `opts.session_id` and returns all ordered commit records after
    /// the effective start LSN that match `opts.origin_filter`.
    pub fn start_replication(
        &self,
        opts: &StartReplicationOptions,
        change_log: &LogicalChangeLog,
    ) -> Result<(LogicalSlot, Vec<LogicalCommitRecord>)> {
        let snapshot_slot = {
            let mut slots = self.lock();
            let Some(slot) = slots.get_mut(&opts.slot_name) else {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("replication slot \"{}\" does not exist", opts.slot_name),
                ));
            };
            if let Some(cause) = slot.invalidation {
                let detail = match cause {
                    SlotInvalidationCause::WalRemoved => {
                        "This slot has been invalidated because it exceeded the maximum reserved size."
                    }
                    SlotInvalidationCause::BranchReset => {
                        "This slot has been invalidated because its branch was reset."
                    }
                    SlotInvalidationCause::BranchDeleted => {
                        "This slot has been invalidated because its branch was deleted."
                    }
                    SlotInvalidationCause::IdleTimeout => {
                        "This slot has been invalidated because it remained idle for too long."
                    }
                };
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("can no longer get changes from replication slot \"{}\"", slot.name),
                )
                .with_detail(detail));
            }
            if let Some(pid) = slot.active_pid
                && pid != opts.session_id.0
            {
                return Err(PgError::new(
                    SqlState::OBJECT_IN_USE,
                    format!("replication slot \"{}\" is active for PID {pid}", slot.name),
                ));
            }
            slot.active_pid = Some(opts.session_id.0);
            slot.inactive_since_ms = None;
            slot.clone()
        };

        let effective_start = if opts.start_lsn == 0 {
            snapshot_slot.confirmed_flush_lsn
        } else {
            opts.start_lsn
        };
        let commits = change_log.commits_since(
            snapshot_slot.branch,
            snapshot_slot.database,
            effective_start,
            opts.origin_filter,
        );
        Ok((snapshot_slot, commits))
    }

    /// Release an active streaming session from `name`.
    pub fn stop_replication(&self, name: &str, session_id: SessionId) -> Result<()> {
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if slot.active_pid == Some(session_id.0) {
            slot.active_pid = None;
            if !slot.is_invalidated() {
                slot.inactive_since_ms = Some(now_unix_ms());
            }
        }
        Ok(())
    }

    /// Monotonically advance `confirmed_flush_lsn` (and optionally `restart_lsn`) on `name`.
    pub fn advance_confirmed_flush(
        &self,
        name: &str,
        confirmed_flush_lsn: u64,
        restart_lsn: Option<u64>,
    ) -> Result<LogicalSlot> {
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("replication slot \"{name}\" does not exist"),
            ));
        };
        if let Some(cause) = slot.invalidation {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "cannot advance invalidated replication slot \"{}\" ({})",
                    slot.name,
                    cause.as_pg_str()
                ),
            ));
        }
        if confirmed_flush_lsn > slot.confirmed_flush_lsn {
            slot.confirmed_flush_lsn = confirmed_flush_lsn;
        }
        if let Some(new_restart) = restart_lsn {
            let capped = new_restart.min(slot.confirmed_flush_lsn);
            if capped > slot.restart_lsn {
                slot.restart_lsn = capped;
            }
        }
        Ok(slot.clone())
    }

    /// Enforce `max_slot_wal_keep_size` (in bytes; negative = unlimited, matching PG default `-1`).
    ///
    /// Slots whose retained change bytes exceed the cap are invalidated with
    /// [`SlotInvalidationCause::WalRemoved`] and transition to [`SlotWalStatus::Lost`].
    pub fn enforce_max_slot_wal_keep_size(
        &self,
        max_slot_wal_keep_size_bytes: i64,
        change_log: &LogicalChangeLog,
    ) -> Vec<(String, SlotInvalidationCause)> {
        let mut invalidated = Vec::new();
        let mut slots = self.lock();
        for slot in slots.values_mut() {
            if slot.is_invalidated() {
                continue;
            }
            if max_slot_wal_keep_size_bytes < 0 {
                slot.wal_status = SlotWalStatus::Reserved;
                continue;
            }
            let limit = max_slot_wal_keep_size_bytes as u64;
            let retained = change_log.retained_bytes_since(slot.branch, slot.database, slot.restart_lsn);
            if retained > limit {
                slot.invalidation = Some(SlotInvalidationCause::WalRemoved);
                slot.wal_status = SlotWalStatus::Lost;
                slot.exported_snapshot = None;
                slot.active_pid = None;
                slot.inactive_since_ms = None;
                invalidated.push((slot.name.clone(), SlotInvalidationCause::WalRemoved));
            } else if retained == limit {
                slot.wal_status = SlotWalStatus::Extended;
            } else {
                slot.wal_status = SlotWalStatus::Reserved;
            }
        }
        invalidated
    }

    /// Invalidate inactive non-invalidated slots idle for at least `timeout_secs` seconds.
    ///
    /// No-op when `timeout_secs == 0`. Returns the number of slots newly invalidated with
    /// [`SlotInvalidationCause::IdleTimeout`].
    pub fn invalidate_idle_slots(&self, now_ms: u64, timeout_secs: u64) -> usize {
        if timeout_secs == 0 {
            return 0;
        }
        let timeout_ms = timeout_secs.saturating_mul(1000);
        let mut count = 0usize;
        let mut slots = self.lock();
        for slot in slots.values_mut() {
            if slot.is_invalidated() || slot.is_active() {
                continue;
            }
            if let Some(since_ms) = slot.inactive_since_ms
                && now_ms.saturating_sub(since_ms) >= timeout_ms
            {
                slot.invalidation = Some(SlotInvalidationCause::IdleTimeout);
                slot.wal_status = SlotWalStatus::Lost;
                slot.exported_snapshot = None;
                slot.inactive_since_ms = None;
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// Invalidate all logical slots on `branch` (called on branch reset or deletion) and clear
    /// retained change records for that branch.
    pub fn invalidate_branch(
        &self,
        branch: BranchId,
        cause: SlotInvalidationCause,
        change_log: &LogicalChangeLog,
    ) -> Vec<String> {
        let mut invalidated = Vec::new();
        {
            let mut slots = self.lock();
            for slot in slots.values_mut() {
                if slot.branch == branch && !slot.is_invalidated() {
                    slot.invalidation = Some(cause);
                    slot.wal_status = SlotWalStatus::Lost;
                    slot.exported_snapshot = None;
                    slot.active_pid = None;
                    slot.inactive_since_ms = None;
                    invalidated.push(slot.name.clone());
                }
            }
        }
        change_log.invalidate_branch(branch);
        invalidated
    }

    /// Detect a changed branch generation (e.g. after `branch reset --at`) and invalidate stale slots.
    pub fn check_branch_generation(
        &self,
        branch: BranchId,
        current_generation: u64,
        change_log: &LogicalChangeLog,
    ) -> Vec<String> {
        let mut stale = Vec::new();
        {
            let mut slots = self.lock();
            for slot in slots.values_mut() {
                if slot.branch == branch
                    && !slot.is_invalidated()
                    && slot.branch_generation != current_generation
                {
                    slot.invalidation = Some(SlotInvalidationCause::BranchReset);
                    slot.wal_status = SlotWalStatus::Lost;
                    slot.exported_snapshot = None;
                    slot.active_pid = None;
                    slot.inactive_since_ms = None;
                    stale.push(slot.name.clone());
                }
            }
        }
        if !stale.is_empty() {
            change_log.invalidate_branch(branch);
        }
        stale
    }

    /// Fetch a snapshot of slot `name`, if it exists.
    pub fn get_slot(&self, name: &str) -> Option<LogicalSlot> {
        self.lock().get(name).cloned()
    }

    /// List all slots, optionally filtered to a single branch.
    pub fn list_slots(&self, branch_filter: Option<BranchId>) -> Vec<LogicalSlot> {
        self.lock()
            .values()
            .filter(|s| branch_filter.is_none_or(|b| s.branch == b))
            .cloned()
            .collect()
    }

    /// Minimum `restart_lsn` among non-invalidated slots on `(branch, database)`.
    pub fn min_restart_lsn(&self, branch: BranchId, database: Oid) -> Option<u64> {
        self.lock()
            .values()
            .filter(|s| s.branch == branch && s.database == database && !s.is_invalidated())
            .map(|s| s.restart_lsn)
            .min()
    }
}
