use super::*;

impl LockManager {
    /// Release ONE count of (session, scope, mode) on `tag` (advisory unlock).
    pub fn release_one(
        &self,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> Result<bool> {
        let s = shard_of(tag);
        let mut st = self.lock_shard(s);
        if is_weak_rel_lock(tag, scope, mode) {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session)
                && let Some(pos) = list
                    .iter()
                    .position(|g| g.tag == *tag && g.scope == scope && g.mode == mode)
            {
                if list[pos].count > 1 {
                    list[pos].count -= 1;
                } else {
                    list.swap_remove(pos);
                    if list.is_empty() {
                        fp.grants.remove(&session);
                    }
                }
                return Ok(true);
            }
        }
        if !self.release_one_in(s, &mut st, session, scope, tag, mode) {
            return Ok(false);
        }
        let mut woken = Vec::new();
        let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
        drop(st);
        self.clear_woken(woken);
        res?;
        Ok(true)
    }

    /// The transactions of other sessions that hold a conflicting lock on `tag`.
    pub fn conflicting_transactions(
        &self,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
    ) -> Result<Vec<(SessionId, TxnId)>> {
        check_mode(tag, mode)?;
        let s = shard_of(tag);
        let st = self.lock_shard(s);
        let mut out = Vec::new();
        for g in st.entries.get(tag).map(|e| e.granted.as_slice()).unwrap_or_default() {
            let LockScope::Transaction { txn, .. } = g.scope else {
                continue;
            };
            if g.session != session && mode.conflicts_with(g.mode)? && !out.contains(&(g.session, txn))
            {
                out.push((g.session, txn));
            }
        }
        // Weak `Relation` locks live in `fp[0..64]` only when no strong lock holds them.
        if is_strong_rel_lock(tag, mode) {
            for b in 0..FP_BUCKETS {
                let fp = self.lock_fp(b);
                for (&sid, list) in &fp.grants {
                    if sid == session {
                        continue;
                    }
                    for g in list {
                        if g.tag != *tag {
                            continue;
                        }
                        let LockScope::Transaction { txn, .. } = g.scope else {
                            continue;
                        };
                        if mode.conflicts_with(g.mode)? && !out.contains(&(sid, txn)) {
                            out.push((sid, txn));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Wait until transaction `txn` of `holder` has ended (PG `VirtualXactLock`).
    pub fn wait_for_transaction(
        &self,
        session: &SessionShared,
        scope: LockScope,
        holder: &SessionShared,
        txn: TxnId,
        limits: &WaitLimits,
    ) -> Result<()> {
        let tag = LockTag::VirtualTransaction {
            branch: holder.branch,
            database: holder.database_oid,
            session: holder.id,
            txn,
        };
        let s = shard_of(&tag);
        {
            let mut st = self.lock_shard(s);
            if holder.running_transaction() != Some(txn) {
                return Ok(());
            }
            let held = st
                .entries
                .get(&tag)
                .is_some_and(|e| e.granted.iter().any(|g| g.session == holder.id));
            if !held {
                let own = LockScope::Transaction { txn, subxact: SubXactId::TOP };
                self.add_grant_in(s, &mut st, &tag, holder.id, own, LockMode::Exclusive);
                // Re-check after `add_grant_in` (which calls `mark_held_shard`) while still holding
                // `shards[s]`: if the holder ended concurrently, `release_txn` may already have
                // scanned `held_shards` without seeing `s`. Release our synthesized grant so the
                // waiter cannot hang forever and the grant cannot leak.
                if holder.running_transaction() != Some(txn) {
                    self.release_one_in(s, &mut st, holder.id, own, &tag, LockMode::Exclusive);
                    return Ok(());
                }
            }
        }
        self.acquire(session, scope, &tag, LockMode::Share, WaitPolicy::Block, limits)?;
        self.release_one(session.id, scope, &tag, LockMode::Share)?;
        Ok(())
    }

    /// The transaction-scope locks of `txn` as `(tag, mode, subtransaction)`.
    pub(crate) fn transaction_locks(
        &self,
        session: SessionId,
        txn: TxnId,
    ) -> Vec<(LockTag, LockMode, SubXactId)> {
        let shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let mut out = Vec::new();
        for st in &shard_guards {
            let tags = st.held_by.get(&session).into_iter().flat_map(|h| h.iter());
            for tag in tags.filter(|t| !matches!(t, LockTag::VirtualTransaction { .. })) {
                for g in st.entries.get(tag).into_iter().flat_map(|e| &e.granted) {
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && g.session == session
                        && x == txn
                    {
                        out.push((tag.clone(), g.mode, subxact));
                    }
                }
            }
        }
        let fp = self.lock_fp(fp_bucket_of(session));
        if let Some(list) = fp.grants.get(&session) {
            for g in list {
                if let LockScope::Transaction { txn: x, subxact } = g.scope
                    && x == txn
                {
                    out.push((g.tag.clone(), g.mode, subxact));
                }
            }
        }
        out
    }

    /// Whether `session` holds `tag` for itself as well as for a transaction.
    pub(crate) fn holds_for_session(&self, session: SessionId, tag: &LockTag) -> bool {
        let st = self.lock_shard(shard_of(tag));
        st.entries
            .get(tag)
            .into_iter()
            .flat_map(|e| &e.granted)
            .any(|g| g.session == session && g.scope == LockScope::Session)
    }

    /// Give `session` the locks of a prepared transaction, moving them from `from` if it holds them.
    pub(crate) fn adopt_locks(
        &self,
        from: Option<SessionId>,
        session: SessionId,
        txn: TxnId,
        locks: &[(LockTag, LockMode, SubXactId)],
    ) -> Result<()> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        for (tag, mode, subxact) in locks {
            let s = shard_of(tag);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, *mode);
            if is_strong_rel_lock(tag, *mode) {
                self.transfer_fp_to_shard(s, &mut shard_guards[s], tag);
            }
            if self.add_grant_in(
                s,
                &mut shard_guards[s],
                tag,
                session,
                LockScope::Transaction { txn, subxact: *subxact },
                *mode,
            ) {
                strong_guard.commit();
            }
        }
        aux.session_txn.insert(session, txn);
        if let Some(from) = from {
            let mut woken = Vec::new();
            for (s, shard_guard) in shard_guards.iter_mut().enumerate() {
                self.release_matching_in(
                    s,
                    shard_guard,
                    from,
                    &|_, g| matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn),
                    &mut woken,
                )?;
            }
            {
                let mut fp = self.lock_fp(fp_bucket_of(from));
                if let Some(list) = fp.grants.get_mut(&from) {
                    list.retain(|g| !matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
                    if list.is_empty() {
                        fp.grants.remove(&from);
                    }
                }
            }
            if aux.session_txn.get(&from) == Some(&txn) {
                aux.session_txn.remove(&from);
            }
            self.clear_woken_aux(&mut aux, woken);
        }
        self.update_aux_active(&aux);
        Ok(())
    }

    /// Release every Transaction-scope grant of `txn` (commit/abort).
    pub fn release_txn(&self, session: SessionId, txn: TxnId) -> Result<()> {
        let mask = {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                list.retain(|g| !matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
                // Keep a small empty Vec alive for this active session to avoid malloc/free churn
                // on every autocommit statement; `release_session` drops it on disconnect.
                if list.is_empty() && list.capacity() > 16 {
                    fp.grants.remove(&session);
                }
            }
            fp.held_shards.get(&session).copied().unwrap_or(0)
        };
        // Remove grants across all held shards (ascending) before waking any waiter.
        let (mut guards, mut touched, mut bits) = (Vec::new(), Vec::new(), mask);
        while bits != 0 {
            let s = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let mut st = self.lock_shard(s);
            let (_, tags) = self.remove_matching_in(s, &mut st, session, &|_, g| matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
            if !tags.is_empty() { touched.push((guards.len(), s, tags)); }
            guards.push(st);
        }
        let (mut woken, mut first_err) = (Vec::new(), None);
        for (gi, s, tags) in touched {
            for tag in &tags {
                if let Err(e) = self.grant_waiters_in(s, &mut guards[gi], tag, &mut woken) { first_err.get_or_insert(e); }
            }
        }
        drop(guards);
        if !woken.is_empty() || self.aux_active.load(Ordering::Acquire) != 0 {
            let mut aux = self.lock_aux();
            if aux.session_txn.get(&session) == Some(&txn) {
                aux.session_txn.remove(&session);
            }
            if let Some(balance) = aux.advisory.get_mut(&session) {
                balance.levels_ended(txn, SubXactId::TOP, None);
            }
            self.clear_woken_aux(&mut aux, woken);
            self.update_aux_active(&aux);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// ROLLBACK TO SAVEPOINT: release Transaction-scope grants of `txn` whose `subxact >= from`.
    pub fn release_subxacts(&self, session: SessionId, txn: TxnId, from: SubXactId) -> Result<()> {
        let mut aux = self.lock_aux();
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.levels_ended(txn, from, None);
        }
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            if let Err(e) = self.release_matching_in(
                s,
                st,
                session,
                &|_, g| {
                    matches!(g.scope, LockScope::Transaction { txn: x, subxact } if x == txn && subxact >= from)
                },
                &mut woken,
            ) {
                first_err.get_or_insert(e);
            }
        }
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                list.retain(|g| {
                    !matches!(g.scope, LockScope::Transaction { txn: x, subxact } if x == txn && subxact >= from)
                });
                if list.is_empty() {
                    fp.grants.remove(&session);
                }
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// RELEASE SAVEPOINT: re-tag grants of `txn` with `subxact >= from` as `into`.
    pub fn reassign_subxacts(
        &self,
        session: SessionId,
        txn: TxnId,
        from: SubXactId,
        into: SubXactId,
    ) -> Result<()> {
        let mut aux = self.lock_aux();
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.levels_ended(txn, from, Some(into));
        }
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        for st in &mut shard_guards {
            let tags: Vec<LockTag> = st
                .held_by
                .get(&session)
                .map(|held| held.iter().cloned().collect())
                .unwrap_or_default();
            for tag in &tags {
                let Some(e) = st.entries.get_mut(tag) else {
                    continue;
                };
                let mut changed = false;
                for g in e.granted.iter_mut() {
                    if g.session != session {
                        continue;
                    }
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && x == txn
                        && subxact >= from
                        && subxact != into
                    {
                        g.scope = LockScope::Transaction { txn, subxact: into };
                        changed = true;
                    }
                }
                if !changed {
                    continue;
                }
                let old = std::mem::take(&mut e.granted);
                let mut merged: Vec<Grant> = Vec::with_capacity(old.len());
                for g in old {
                    if let Some(m) = merged
                        .iter_mut()
                        .find(|m| m.session == g.session && m.scope == g.scope && m.mode == g.mode)
                    {
                        m.count = m.count.saturating_add(g.count);
                        m.granted_unix_ms = m.granted_unix_ms.min(g.granted_unix_ms);
                        // Merged away one duplicate Grant holding a strong refcount slot.
                        self.dec_strong_rel(tag, g.mode);
                    } else {
                        merged.push(g);
                    }
                }
                e.granted = merged;
            }
        }
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                let mut changed = false;
                for g in list.iter_mut() {
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && x == txn
                        && subxact >= from
                        && subxact != into
                    {
                        g.scope = LockScope::Transaction { txn, subxact: into };
                        changed = true;
                    }
                }
                if changed {
                    let old = std::mem::take(list);
                    let mut merged: Vec<FastGrant> = Vec::with_capacity(old.len());
                    for g in old {
                        if let Some(m) = merged
                            .iter_mut()
                            .find(|m| m.tag == g.tag && m.scope == g.scope && m.mode == g.mode)
                        {
                            m.count = m.count.saturating_add(g.count);
                            m.granted_unix_ms = m.granted_unix_ms.min(g.granted_unix_ms);
                        } else {
                            merged.push(g);
                        }
                    }
                    *list = merged;
                }
            }
        }
        Ok(())
    }

    /// Release every Session-scope grant of `session` and remove any queued waiter.
    pub fn release_session(&self, session: SessionId) -> Result<usize> {
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            fp.grants.remove(&session);
        }
        let mut aux = self.lock_aux();
        aux.advisory.remove(&session);
        self.update_aux_active(&aux);
        let dequeued = aux.waiting_on.remove(&session).map(|(tag, _)| tag);
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        if let Some(ref tag) = dequeued {
            let s = shard_of(tag);
            if let Some(e) = shard_guards[s].entries.get_mut(tag) {
                let mut i = 0;
                while i < e.waiters.len() {
                    if e.waiters[i].session == session {
                        if let Some(w) = e.waiters.remove(i) {
                            self.dec_strong_rel(tag, w.mode);
                            w.slot.cv.notify_all();
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let mut total = 0usize;
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            match self.release_matching_in(
                s,
                st,
                session,
                &|_, g| g.scope == LockScope::Session,
                &mut woken,
            ) {
                Ok(n) => total += n,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(ref tag) = dequeued {
            let s = shard_of(tag);
            if let Err(e) = self.grant_waiters_in(s, &mut shard_guards[s], tag, &mut woken) {
                first_err.get_or_insert(e);
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(total),
        }
    }
}
