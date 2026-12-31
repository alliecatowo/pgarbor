use super::super::*;

impl LockManager {
    pub(super) fn wait_for_grant(
        &self,
        session: &SessionShared,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        limits: &WaitLimits,
        slot: &Arc<WaitSlot>,
    ) -> Result<AcquireResult> {
        let sid = session.id;
        let start = Instant::now();
        let mut deadlock_at = start + Duration::from_millis(limits.deadlock_timeout_ms);
        let lock_deadline = (limits.lock_timeout_ms > 0)
            .then(|| start + Duration::from_millis(limits.lock_timeout_ms));
        let mut deadlock_checked = false;
        let mut logged_wait = false;
        pgarbor_common::block_hook::about_to_block();
        loop {
            let guard = lock_slot(slot);
            // Granted is observed BEFORE any timeout / interrupt evaluation.
            let step = if *guard == WaitStatus::Granted {
                Step::Granted
            } else if let Err(e) = session.interrupts.check() {
                Step::Fail(e)
            } else {
                let now = Instant::now();
                if lock_deadline.is_some_and(|d| now >= d) {
                    Step::Fail(error::lock_timeout())
                } else if limits.statement_deadline.is_some_and(|d| now >= d) {
                    Step::Fail(error::statement_timeout())
                } else if !deadlock_checked && now >= deadlock_at {
                    Step::Deadlock
                } else {
                    let mut wait = POLL;
                    let mut bound = |d: Option<Instant>| {
                        if let Some(d) = d {
                            wait = wait.min(d.saturating_duration_since(now));
                        }
                    };
                    if !deadlock_checked {
                        bound(Some(deadlock_at));
                    }
                    bound(lock_deadline);
                    bound(limits.statement_deadline);
                    bound(session.interrupts.deadline());
                    Step::Sleep(wait.max(Duration::from_millis(1)))
                }
            };
            match step {
                Step::Granted => {
                    drop(guard);
                    if logged_wait && session.interrupts.log_lock_waits() {
                        log_lock_wait_event(session, sid, "acquired", mode, tag, start);
                    }
                    self.clear_woken(vec![(sid, Arc::clone(slot))]);
                    return Ok(AcquireResult::Acquired { newly: true });
                }
                Step::Fail(e) => {
                    drop(guard);
                    let _ = self.cancel_wait(sid, scope, tag, mode, slot);
                    if e.sqlstate == pgarbor_common::SqlState::LOCK_NOT_AVAILABLE
                        && session.interrupts.log_lock_failures()
                    {
                        log_lock_failure_event(session, sid, mode, tag);
                    }
                    return Err(e);
                }
                Step::Deadlock => {
                    drop(guard);
                    if self.cancel_yielding(sid) {
                        deadlock_at =
                            Instant::now() + Duration::from_millis(limits.deadlock_timeout_ms);
                        continue;
                    }
                    deadlock_checked = true;
                    match self.deadlock_check(sid, tag, slot) {
                        Ok(DeadlockOutcome::Clear) => {
                            if session.interrupts.log_lock_waits() {
                                logged_wait = true;
                                log_lock_wait_event(session, sid, "still waiting for", mode, tag, start);
                            }
                        }
                        Ok(DeadlockOutcome::Granted) => {
                            self.clear_woken(vec![(sid, Arc::clone(slot))]);
                            return Ok(AcquireResult::Acquired { newly: true });
                        }
                        Ok(DeadlockOutcome::Victim(e)) => return Err(e),
                        Err(e) => {
                            let _ = self.cancel_wait(sid, scope, tag, mode, slot);
                            return Err(e);
                        }
                    }
                }
                Step::Sleep(d) => {
                    let (g, _) = slot.cv.wait_timeout(guard, d).unwrap_or_else(|e| e.into_inner());
                    drop(g);
                }
            }
        }
    }

    fn deadlock_check(
        &self,
        sid: SessionId,
        tag: &LockTag,
        slot: &Arc<WaitSlot>,
    ) -> Result<DeadlockOutcome> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        if *lock_slot(slot) == WaitStatus::Granted {
            return Ok(DeadlockOutcome::Granted);
        }
        // Build a consistent snapshot of heavyweight entries for `deadlock::check`.
        // Weak fast-path locks cannot participate in any cycle: any conflicting strong request
        // already transferred them into `shards[s]`.
        let mut tmp = LockTable {
            serving: aux.serving.clone(),
            session_txn: aux.session_txn.clone(),
            ..LockTable::default()
        };
        for guard in &shard_guards {
            for (t, entry) in &guard.entries {
                if !entry.is_empty() {
                    tmp.entries.insert(t.clone(), entry.clone());
                }
            }
        }
        match deadlock::check(&tmp, sid)? {
            Verdict::Clear => Ok(DeadlockOutcome::Clear),
            Verdict::Rearrange(orders) => {
                let mut woken = Vec::new();
                for (t, order) in &orders {
                    let s = shard_of(t);
                    if let Some(e) = shard_guards[s].entries.get_mut(t) {
                        e.waiters = order.iter().filter_map(|i| e.waiters.get(*i).cloned()).collect();
                    }
                }
                for t in orders.keys() {
                    let s = shard_of(t);
                    self.grant_waiters_in(s, &mut shard_guards[s], t, &mut woken)?;
                }
                self.clear_woken_aux(&mut aux, woken);
                Ok(DeadlockOutcome::Clear)
            }
            Verdict::Deadlock(cycle) => {
                let err = deadlock::deadlock_error(&cycle)?;
                self.clear_woken_aux(&mut aux, vec![(sid, Arc::clone(slot))]);
                let s = shard_of(tag);
                let mut woken = Vec::new();
                self.remove_waiter_in(&mut shard_guards[s], tag, slot);
                let _ = self.grant_waiters_in(s, &mut shard_guards[s], tag, &mut woken);
                self.clear_woken_aux(&mut aux, woken);
                Ok(DeadlockOutcome::Victim(err))
            }
        }
    }

    fn cancel_wait(
        &self,
        sid: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        slot: &Arc<WaitSlot>,
    ) -> Result<()> {
        let s = shard_of(tag);
        let mut aux = self.lock_aux();
        let mut st = self.lock_shard(s);
        self.clear_woken_aux(&mut aux, vec![(sid, Arc::clone(slot))]);
        let granted = *lock_slot(slot) == WaitStatus::Granted;
        if granted {
            self.release_one_in(s, &mut st, sid, scope, tag, mode);
        } else {
            self.remove_waiter_in(&mut st, tag, slot);
        }
        let mut woken = Vec::new();
        let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
        self.clear_woken_aux(&mut aux, woken);
        res
    }
}

fn log_lock_wait_event(
    session: &SessionShared,
    sid: SessionId,
    verb: &str,
    mode: LockMode,
    tag: &LockTag,
    start: Instant,
) {
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let mode_name = mode.pg_name().unwrap_or("lock");
    let desc = tag.describe().unwrap_or_default();
    session.interrupts.emit_lock_wait(&format!(
        "LOG:  process {} {verb} {mode_name} on {desc} after {elapsed_ms:.3} ms",
        sid.0
    ));
}

pub(super) fn log_lock_failure_event(
    session: &SessionShared,
    sid: SessionId,
    mode: LockMode,
    tag: &LockTag,
) {
    let mode_name = mode.pg_name().unwrap_or("lock");
    let desc = tag.describe().unwrap_or_default();
    session.interrupts.emit_lock_wait(&format!(
        "LOG:  process {} could not obtain {mode_name} on {desc}",
        sid.0
    ));
}
