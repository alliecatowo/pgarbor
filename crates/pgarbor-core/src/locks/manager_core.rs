use super::*;

impl LockManager {
    /// Add one count of `(session, scope, mode)` on `tag` inside `shards[s]`.
    /// Returns `true` when a new `Grant` entry was created.
    pub(super) fn add_grant_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        session: SessionId,
        scope: LockScope,
        mode: LockMode,
    ) -> bool {
        let entry = st.entries.entry(tag.clone()).or_default();
        let newly = if let Some(g) = entry
            .granted
            .iter_mut()
            .find(|g| g.session == session && g.scope == scope && g.mode == mode)
        {
            g.count = g.count.saturating_add(1);
            false
        } else {
            entry.granted.push(Grant {
                session,
                scope,
                mode,
                count: 1,
                granted_unix_ms: unix_ms(),
            });
            true
        };
        match st.held_by.get_mut(&session) {
            Some(held) => held.insert(tag.clone()),
            None => {
                st.held_by.insert(session, HeldTags::One(tag.clone()));
                self.mark_held_shard(session, s);
            }
        }
        newly
    }

    fn forget_held_if_none_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        session: SessionId,
    ) {
        let still = st
            .entries
            .get(tag)
            .is_some_and(|e| e.granted.iter().any(|g| g.session == session));
        if !still
            && let Some(tags) = st.held_by.get_mut(&session)
            && tags.remove(tag)
        {
            st.held_by.remove(&session);
            self.clear_held_shard(session, s);
        }
    }

    pub(super) fn held_count_in(
        st: &ShardTable,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
        scope: LockScope,
    ) -> u32 {
        st.entries
            .get(tag)
            .into_iter()
            .flat_map(|e| &e.granted)
            .filter(|g| g.session == session && g.mode == mode && g.scope == scope)
            .map(|g| g.count)
            .sum()
    }

    pub(super) fn release_one_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> bool {
        let Some(entry) = st.entries.get_mut(tag) else {
            return false;
        };
        let Some(pos) = entry
            .granted
            .iter()
            .position(|g| g.session == session && g.scope == scope && g.mode == mode)
        else {
            return false;
        };
        if entry.granted[pos].count > 1 {
            entry.granted[pos].count -= 1;
        } else {
            let removed = entry.granted.remove(pos);
            self.dec_strong_rel(tag, removed.mode);
        }
        self.forget_held_if_none_in(s, st, tag, session);
        true
    }

    pub(super) fn grant_waiters_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        woken: &mut Vec<WokenWaiter>,
    ) -> Result<()> {
        let queue = match st.entries.get_mut(tag) {
            Some(e) => std::mem::take(&mut e.waiters),
            None => return Ok(()),
        };
        let mut kept: VecDeque<Waiter> = VecDeque::with_capacity(queue.len());
        let mut iter = queue.into_iter();
        let mut failure: Option<PgError> = None;
        while let Some(w) = iter.next() {
            let granted = st.entries.get(tag).map(|e| e.granted.as_slice()).unwrap_or_default();
            match grantable(granted, &kept, w.session, w.mode) {
                Ok(true) => {
                    let newly = self.add_grant_in(s, st, tag, w.session, w.scope, w.mode);
                    // A promoted strong waiter keeps its refcount slot if newly created; if it
                    // merged into an existing grant, drop the duplicate refcount.
                    if !newly {
                        self.dec_strong_rel(tag, w.mode);
                    }
                    *lock_slot(&w.slot) = WaitStatus::Granted;
                    w.slot.cv.notify_all();
                    woken.push((w.session, w.slot));
                }
                Ok(false) => kept.push_back(w),
                Err(e) => {
                    kept.push_back(w);
                    kept.extend(iter.by_ref());
                    failure = Some(e);
                    break;
                }
            }
        }
        let empty = match st.entries.get_mut(tag) {
            Some(e) => {
                e.waiters = kept;
                e.is_empty()
            }
            None => false,
        };
        if empty {
            st.entries.remove(tag);
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub(super) fn remove_matching_in(&self, s: usize, st: &mut ShardTable, session: SessionId, pred: &dyn Fn(&LockTag, &Grant) -> bool) -> (usize, Vec<LockTag>) {
        let Some(held) = st.held_by.remove(&session) else { return (0, Vec::new()); };
        let (mut removed, mut touched, mut remaining) = (0usize, Vec::new(), None::<HeldTags>);
        let release_tag = |tag: LockTag, st: &mut ShardTable, removed: &mut usize, touched: &mut Vec<LockTag>, remaining: &mut Option<HeldTags>| {
            let (mut n, mut still_held, mut has_waiters, mut empty) = (0usize, false, false, false);
            if let Some(e) = st.entries.get_mut(&tag) {
                let mut i = 0;
                while i < e.granted.len() {
                    if e.granted[i].session == session {
                        if pred(&tag, &e.granted[i]) {
                            let g = e.granted.swap_remove(i);
                            self.dec_strong_rel(&tag, g.mode);
                            n += 1;
                            continue;
                        }
                        still_held = true;
                    }
                    i += 1;
                }
                has_waiters = !e.waiters.is_empty();
                empty = e.is_empty();
            }
            *removed += n;
            if empty { st.entries.remove(&tag); } else if n > 0 && has_waiters { touched.push(tag.clone()); }
            if still_held {
                match remaining {
                    Some(rem) => rem.insert(tag),
                    None => *remaining = Some(HeldTags::One(tag)),
                }
            }
        };
        match held {
            HeldTags::One(tag) => release_tag(tag, st, &mut removed, &mut touched, &mut remaining),
            HeldTags::Many(set) => { for tag in set { release_tag(tag, st, &mut removed, &mut touched, &mut remaining); } }
        }
        match remaining {
            Some(rem) if !rem.is_empty() => { st.held_by.insert(session, rem); }
            _ => { self.clear_held_shard(session, s); }
        }
        (removed, touched)
    }

    pub(super) fn release_matching_in(&self, s: usize, st: &mut ShardTable, session: SessionId, pred: &dyn Fn(&LockTag, &Grant) -> bool, woken: &mut Vec<WokenWaiter>) -> Result<usize> {
        let (removed, touched) = self.remove_matching_in(s, st, session, pred);
        let mut first_err = None;
        for tag in &touched {
            if let Err(e) = self.grant_waiters_in(s, st, tag, woken) { first_err.get_or_insert(e); }
        }
        match first_err { Some(e) => Err(e), None => Ok(removed) }
    }

    fn remove_waiter_in(&self, st: &mut ShardTable, tag: &LockTag, slot: &Arc<WaitSlot>) {
        if let Some(e) = st.entries.get_mut(tag) {
            let mut i = 0;
            while i < e.waiters.len() {
                if Arc::ptr_eq(&e.waiters[i].slot, slot) {
                    if let Some(w) = e.waiters.remove(i) {
                        self.dec_strong_rel(tag, w.mode);
                    }
                } else {
                    i += 1;
                }
            }
        }
    }

    pub(super) fn clear_woken_aux(&self, aux: &mut AuxTable, woken: Vec<WokenWaiter>) {
        for (sid, slot) in woken {
            if let Some((_, cur)) = aux.waiting_on.get(&sid)
                && Arc::ptr_eq(cur, &slot)
            {
                aux.waiting_on.remove(&sid);
            }
        }
    }

    pub(super) fn clear_woken(&self, woken: Vec<WokenWaiter>) {
        if woken.is_empty() {
            return;
        }
        let mut aux = self.lock_aux();
        self.clear_woken_aux(&mut aux, woken);
    }

    /// Transfer all weak fast-path grants for `tag` from `fp[0..64]` into `shards[s]`
    /// (caller holds `shards[s]`, and `strong_rel_refs[bucket]` is already `> 0`).
    pub(super) fn transfer_fp_to_shard(&self, s: usize, st: &mut ShardTable, tag: &LockTag) {
        let bit = 1u64 << s;
        for b in 0..FP_BUCKETS {
            let mut fp = self.lock_fp(b);
            let mut touched_sessions: Vec<SessionId> = Vec::new();
            let mut moved: Vec<(SessionId, FastGrant)> = Vec::new();
            for (&sid, list) in fp.grants.iter_mut() {
                let mut i = 0;
                while i < list.len() {
                    if list[i].tag == *tag {
                        let fg = list.swap_remove(i);
                        moved.push((sid, fg));
                        if !touched_sessions.contains(&sid) {
                            touched_sessions.push(sid);
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            if moved.is_empty() {
                continue;
            }
            fp.grants.retain(|_, list| !list.is_empty());
            for (sid, fg) in moved {
                let entry = st.entries.entry(fg.tag.clone()).or_default();
                if let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == fg.scope && g.mode == fg.mode)
                {
                    g.count = g.count.saturating_add(fg.count);
                    g.granted_unix_ms = g.granted_unix_ms.min(fg.granted_unix_ms);
                } else {
                    entry.granted.push(Grant {
                        session: sid,
                        scope: fg.scope,
                        mode: fg.mode,
                        count: fg.count,
                        granted_unix_ms: fg.granted_unix_ms,
                    });
                }
                match st.held_by.get_mut(&sid) {
                    Some(held) => held.insert(fg.tag),
                    None => {
                        st.held_by.insert(sid, HeldTags::One(fg.tag));
                    }
                }
            }
            for sid in touched_sessions {
                *fp.held_shards.entry(sid).or_insert(0) |= bit;
            }
        }
    }

    /// Try acquiring a transaction-scoped weak `Relation` lock on the per-session fast path.
    /// Returns `Some(res)` if handled completely on the fast path, `None` if a strong lock is
    /// active/pending on this relation hash bucket.
    fn try_acquire_fast_path(
        &self,
        sid: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> Option<AcquireResult> {
        let bucket = strong_rel_bucket(tag)?;
        if self.strong_rel_refs[bucket].0.load(Ordering::Acquire) != 0 {
            return None;
        }
        let mut fp = self.lock_fp(fp_bucket_of(sid));
        let list = fp.grants.entry(sid).or_default();
        let (pos, newly) = if let Some(idx) = list
            .iter()
            .position(|g| g.tag == *tag && g.scope == scope && g.mode == mode)
        {
            list[idx].count = list[idx].count.saturating_add(1);
            (idx, false)
        } else {
            let idx = list.len();
            list.push(FastGrant {
                tag: tag.clone(),
                scope,
                mode,
                count: 1,
                granted_unix_ms: unix_ms(),
            });
            (idx, true)
        };
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.strong_rel_refs[bucket].0.load(Ordering::SeqCst) == 0 {
            return Some(AcquireResult::Acquired { newly });
        }
        // A strong locker arrived concurrently: undo and fall back to the heavyweight shard.
        if newly {
            list.swap_remove(pos);
        } else {
            list[pos].count -= 1;
        }
        None
    }

    /// Acquire `mode` on `tag` for `session` with `scope`.
    pub fn acquire(
        &self,
        session: &SessionShared,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        policy: WaitPolicy,
        limits: &WaitLimits,
    ) -> Result<AcquireResult> {
        check_mode(tag, mode)?;
        let sid = session.id;

        // Layer 1: uncontended per-session fast path for weak `Relation` locks.
        if is_weak_rel_lock(tag, scope, mode)
            && let Some(res) = self.try_acquire_fast_path(sid, scope, tag, mode)
        {
            return Ok(res);
        }

        let s = shard_of(tag);
        let is_strong = is_strong_rel_lock(tag, mode);

        // Layer 2: single-shard fast path (no `aux` lock for non-conflicting acquires).
        {
            let mut st = self.lock_shard(s);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, mode);
            if is_strong {
                self.transfer_fp_to_shard(s, &mut st, tag);
            }
            if let Some(entry) = st.entries.get_mut(tag)
                && let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == scope && g.mode == mode)
            {
                g.count = g.count.saturating_add(1);
                return Ok(AcquireResult::Acquired { newly: false });
            }
            let joined = match st.entries.get(tag) {
                Some(e) => join(e, sid, mode)?,
                None => Join::Grant,
            };
            match joined {
                Join::Grant => {
                    let newly = self.add_grant_in(s, &mut st, tag, sid, scope, mode);
                    if newly {
                        strong_guard.commit();
                    }
                    return Ok(AcquireResult::Acquired { newly });
                }
                Join::Wait(_) if policy != WaitPolicy::Block => {
                    drop(strong_guard);
                    drop(st);
                    if policy == WaitPolicy::NoWait && session.interrupts.log_lock_failures() {
                        log_lock_failure_event(session, sid, mode, tag);
                    }
                    return Ok(AcquireResult::NotAvailable);
                }
                _ => {
                    // Drop `st` before acquiring `aux` to respect `aux -> shards[s]`.
                }
            }
        }

        // Layer 3: slow path (must wait, check immediate deadlock, or re-evaluate under `aux`).
        let slot;
        let event;
        {
            let mut aux = self.lock_aux();
            let mut st = self.lock_shard(s);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, mode);
            if is_strong {
                self.transfer_fp_to_shard(s, &mut st, tag);
            }
            if let Some(entry) = st.entries.get_mut(tag)
                && let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == scope && g.mode == mode)
            {
                g.count = g.count.saturating_add(1);
                return Ok(AcquireResult::Acquired { newly: false });
            }
            let joined = match st.entries.get(tag) {
                Some(e) => join(e, sid, mode)?,
                None => Join::Grant,
            };
            let place = match joined {
                Join::Grant => {
                    let newly = self.add_grant_in(s, &mut st, tag, sid, scope, mode);
                    if newly {
                        strong_guard.commit();
                    }
                    return Ok(AcquireResult::Acquired { newly });
                }
                _ if policy != WaitPolicy::Block => {
                    drop(strong_guard);
                    drop(st);
                    drop(aux);
                    if policy == WaitPolicy::NoWait && session.interrupts.log_lock_failures() {
                        log_lock_failure_event(session, sid, mode, tag);
                    }
                    return Ok(AcquireResult::NotAvailable);
                }
                Join::Deadlock(i) => {
                    let other = st.entries.get(tag).and_then(|e| e.waiters.get(i));
                    let other = other.ok_or_else(|| {
                        error::internal("the waiter of a deadlock is gone".to_string())
                    })?;
                    return Err(simple_deadlock(&aux.serving, tag, sid, scope, mode, other)?);
                }
                Join::Wait(place) => place,
            };
            event = tag.wait_event()?;
            slot = WaitSlot::new();
            let waiter = Waiter {
                session: sid,
                scope,
                mode,
                slot: Arc::clone(&slot),
                since: Instant::now(),
                since_unix_ms: unix_ms(),
            };
            let entry = st.entries.entry(tag.clone()).or_default();
            entry.waiters.insert(place, waiter);
            strong_guard.commit();
            aux.waiting_on.insert(sid, (tag.clone(), Arc::clone(&slot)));
            if let LockScope::Transaction { txn, .. } = scope {
                aux.session_txn.insert(sid, txn);
                self.update_aux_active(&aux);
            }
        }
        session.update_activity(|a| a.wait = Some(WaitEvent { event_type: "Lock", event }));
        let res = self.wait_for_grant(session, scope, tag, mode, limits, &slot);
        session.update_activity(|a| a.wait = None);
        res
    }

    fn wait_for_grant(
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

fn log_lock_failure_event(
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
