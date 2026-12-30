use super::*;

impl LockManager {
    pub fn advisory_spare(&self, session: SessionId, tag: &LockTag, mode: LockMode) -> bool {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut aux = self.lock_aux();
        let Some(balance) = aux.advisory.get_mut(&session) else {
            return false;
        };
        let key = (tag.clone(), mode, LockScope::Session);
        let spare = balance.get(&key) > 0;
        if spare {
            balance.add(key, -1);
        }
        spare
    }

    pub fn advisory_locked(
        &self,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) {
        let mut aux = self.lock_aux();
        aux.advisory
            .entry(session)
            .or_default()
            .calls
            .push(((tag.clone(), mode, scope), 1));
        self.update_aux_active(&aux);
    }

    pub fn advisory_release(
        &self,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
        note: bool,
    ) -> Result<bool> {
        let s = shard_of(tag);
        let mut aux = self.lock_aux();
        let mut st = self.lock_shard(s);
        let key = (tag.clone(), mode, LockScope::Session);
        let balance = aux.advisory.get(&session).map_or(0, |b| b.get(&key));
        if balance < 0 {
            aux.advisory.entry(session).or_default().add(key.clone(), 1);
            self.update_aux_active(&aux);
        } else {
            if balance > 0
                && i64::from(Self::held_count_in(&st, session, tag, mode, LockScope::Session))
                    <= balance
            {
                return Ok(false);
            }
            if !self.release_one_in(s, &mut st, session, LockScope::Session, tag, mode) {
                return Ok(false);
            }
            let mut woken = Vec::new();
            let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
            self.clear_woken_aux(&mut aux, woken);
            res?;
        }
        if note {
            aux.advisory.entry(session).or_default().calls.push((key, -1));
            self.update_aux_active(&aux);
        }
        Ok(true)
    }

    pub fn advisory_release_all(&self, session: SessionId, note: bool) -> Result<()> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let is_advisory = |tag: &LockTag| matches!(tag, LockTag::Advisory { .. });
        if note {
            let mut keys: BTreeSet<(LockTag, LockMode)> = BTreeSet::new();
            for st in &shard_guards {
                for tag in st
                    .held_by
                    .get(&session)
                    .into_iter()
                    .flat_map(|h| h.iter())
                    .filter(|t| is_advisory(t))
                {
                    let grants = st.entries.get(tag).into_iter().flat_map(|e| &e.granted);
                    keys.extend(
                        grants
                            .filter(|g| g.session == session && g.scope == LockScope::Session)
                            .map(|g| (tag.clone(), g.mode)),
                    );
                }
            }
            let owed = aux.advisory.get(&session).into_iter().flat_map(|b| b.keys.keys());
            keys.extend(
                owed.filter(|k| k.2 == LockScope::Session)
                    .map(|k| (k.0.clone(), k.1)),
            );
            let mut calls = Vec::new();
            for (tag, mode) in keys {
                let s = shard_of(&tag);
                let held = i64::from(Self::held_count_in(
                    &shard_guards[s],
                    session,
                    &tag,
                    mode,
                    LockScope::Session,
                ));
                let key = (tag, mode, LockScope::Session);
                let virtual_count = held - aux.advisory.get(&session).map_or(0, |b| b.get(&key));
                calls.push((key, -virtual_count));
            }
            aux.advisory.entry(session).or_default().calls.extend(calls);
            self.update_aux_active(&aux);
        }
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.keys.retain(|k, _| k.2 != LockScope::Session);
        }
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            if let Err(e) = self.release_matching_in(
                s,
                st,
                session,
                &|tag, g| g.scope == LockScope::Session && is_advisory(tag),
                &mut woken,
            ) {
                first_err.get_or_insert(e);
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn advisory_mark(&self, session: SessionId) -> usize {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return 0;
        }
        self.lock_aux().advisory.get(&session).map_or(0, |b| b.calls.len())
    }

    pub fn advisory_rewind(&self, session: SessionId, mark: usize) {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(balance) = self.lock_aux().advisory.get_mut(&session) {
            balance.rewind(mark);
        }
    }

    pub fn advisory_settle(&self, session: &SessionShared, limits: &WaitLimits) -> Result<()> {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let (owed, policy) = {
            let mut aux = self.lock_aux();
            let Some(balance) = aux.advisory.get_mut(&session.id) else {
                return Ok(());
            };
            let policy = if balance.gave_up { WaitPolicy::Block } else { WaitPolicy::NoWait };
            balance.gave_up = false;
            balance.calls.clear();
            let mut owed = Vec::new();
            let mut spare = Vec::new();
            balance.keys.retain(|key, n| {
                if *n < 0 {
                    owed.push((key.clone(), n.unsigned_abs()));
                } else {
                    spare.push((key.clone(), *n));
                }
                *n < 0
            });
            if owed.is_empty() {
                aux.advisory.remove(&session.id);
                self.update_aux_active(&aux);
            }
            let mut woken = Vec::new();
            for ((tag, mode, scope), n) in spare {
                let s = shard_of(&tag);
                let mut st = self.lock_shard(s);
                for _ in 0..n {
                    self.release_one_in(s, &mut st, session.id, scope, &tag, mode);
                }
                self.grant_waiters_in(s, &mut st, &tag, &mut woken)?;
            }
            self.clear_woken_aux(&mut aux, woken);
            (owed, policy)
        };
        for (key, n) in owed {
            let (tag, mode, scope) = &key;
            for _ in 0..n {
                let got = self.acquire(session, *scope, tag, *mode, policy, limits)?;
                if !matches!(got, AcquireResult::Acquired { .. }) {
                    break;
                }
                let mut aux = self.lock_aux();
                aux.advisory.entry(session.id).or_default().add(key.clone(), 1);
                self.update_aux_active(&aux);
            }
        }
        Ok(())
    }

    pub fn release_session_where(
        &self,
        session: SessionId,
        filter: &dyn Fn(&LockTag) -> bool,
    ) -> Result<usize> {
        let mut total = 0usize;
        let mut woken = Vec::new();
        let mut first_err = None;
        for s in 0..LOCK_SHARDS {
            let mut st = self.lock_shard(s);
            match self.release_matching_in(
                s,
                &mut st,
                session,
                &|tag, g| g.scope == LockScope::Session && filter(tag),
                &mut woken,
            ) {
                Ok(n) => total += n,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        self.clear_woken(woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(total),
        }
    }

    pub fn serve(&self, reader: SessionId, caller: SessionId) {
        self.lock_aux().serving.insert(reader, caller);
    }

    pub fn end_serving(&self, reader: SessionId) {
        self.lock_aux().serving.remove(&reader);
    }

    pub fn wake(&self, session: SessionId) -> Result<()> {
        let slot = self.lock_aux().waiting_on.get(&session).map(|(_, s)| Arc::clone(s));
        if let Some(slot) = slot {
            drop(lock_slot(&slot));
            slot.cv.notify_all();
        }
        Ok(())
    }

    pub fn holds(&self, session: SessionId, tag: &LockTag, mode: LockMode) -> Result<bool> {
        let st = self.lock_shard(shard_of(tag));
        if st
            .entries
            .get(tag)
            .is_some_and(|e| e.granted.iter().any(|g| g.session == session && g.mode == mode))
        {
            return Ok(true);
        }
        if matches!(tag, LockTag::Relation { .. }) && is_weak_rel_mode(mode) {
            let fp = self.lock_fp(fp_bucket_of(session));
            if fp
                .grants
                .get(&session)
                .is_some_and(|list| list.iter().any(|g| g.tag == *tag && g.mode == mode))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn has_other_key_locks_with_prefixes(
        &self,
        session: SessionId,
        branch: pgarbor_common::BranchId,
        database: pgarbor_common::Oid,
        prefixes: &[&[u8]],
    ) -> bool {
        if prefixes.is_empty() {
            return false;
        }
        for s in 0..LOCK_SHARDS {
            let st = self.lock_shard(s);
            for (tag, entry) in &st.entries {
                let LockTag::Key { branch: b, database: d, key } = tag else {
                    continue;
                };
                if *b != branch || *d != database {
                    continue;
                }
                if !prefixes.iter().any(|p| key.starts_with(p)) {
                    continue;
                }
                if entry.granted.iter().any(|g| g.session != session)
                    || entry.waiters.iter().any(|w| w.session != session)
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_other_key_locks_with_prefix(
        &self,
        session: SessionId,
        branch: pgarbor_common::BranchId,
        database: pgarbor_common::Oid,
        prefix: &[u8],
    ) -> bool {
        self.has_other_key_locks_with_prefixes(session, branch, database, &[prefix])
    }

    pub fn snapshot(&self) -> Result<Vec<LockInfo>> {
        self.snapshot_as(None)
    }

    pub fn snapshot_as(&self, viewer: Option<SessionId>) -> Result<Vec<LockInfo>> {
        let mut rows: Vec<(LockTag, LockInfo)> = Vec::new();
        {
            let aux = self.lock_aux();
            let shard_guards: Vec<MutexGuard<'_, ShardTable>> =
                (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
            let fp_guards: Vec<MutexGuard<'_, FpState>> =
                (0..FP_BUCKETS).map(|b| self.lock_fp(b)).collect();
            let balance = viewer.and_then(|v| Some((v, aux.advisory.get(&v)?)));
            for ((tag, mode, scope), n) in balance.iter().flat_map(|(_, b)| &b.keys) {
                if let (true, Some(viewer)) = (*n < 0, viewer) {
                    rows.push((
                        tag.clone(),
                        LockInfo {
                            tag: tag_info(tag, tag.locktype()?),
                            session: viewer,
                            mode: *mode,
                            granted: true,
                            scope: *scope,
                            wait_start_unix_ms: None,
                        },
                    ));
                }
            }
            for st in &shard_guards {
                for (tag, e) in &st.entries {
                    let locktype = tag.locktype()?;
                    for g in &e.granted {
                        let spare = balance
                            .filter(|(v, _)| *v == g.session)
                            .map_or(0, |(_, b)| b.get(&(tag.clone(), g.mode, g.scope)));
                        if spare > 0 && i64::from(g.count) <= spare {
                            continue;
                        }
                        rows.push((
                            tag.clone(),
                            LockInfo {
                                tag: tag_info(tag, locktype),
                                session: g.session,
                                mode: g.mode,
                                granted: true,
                                scope: g.scope,
                                wait_start_unix_ms: None,
                            },
                        ));
                    }
                    for w in &e.waiters {
                        rows.push((
                            tag.clone(),
                            LockInfo {
                                tag: tag_info(tag, locktype),
                                session: w.session,
                                mode: w.mode,
                                granted: false,
                                scope: w.scope,
                                wait_start_unix_ms: Some(w.since_unix_ms),
                            },
                        ));
                    }
                }
            }
            for fp in &fp_guards {
                for (&sid, list) in &fp.grants {
                    for g in list {
                        let locktype = g.tag.locktype()?;
                        rows.push((
                            g.tag.clone(),
                            LockInfo {
                                tag: tag_info(&g.tag, locktype),
                                session: sid,
                                mode: g.mode,
                                granted: true,
                                scope: g.scope,
                                wait_start_unix_ms: None,
                            },
                        ));
                    }
                }
            }
        }
        rows.sort_by(|a, b| {
            (a.1.session, std::cmp::Reverse(a.1.granted), a.1.tag.locktype, &a.0, a.1.mode).cmp(&(
                b.1.session,
                std::cmp::Reverse(b.1.granted),
                b.1.tag.locktype,
                &b.0,
                b.1.mode,
            ))
        });
        Ok(rows.into_iter().map(|(_, i)| i).collect())
    }

    pub fn key_waits(&self) -> Result<Vec<KeyWait>> {
        let aux = self.lock_aux();
        let mut waits = Vec::new();
        for (session, (tag, _)) in &aux.waiting_on {
            let LockTag::Key { key, .. } = tag else {
                continue;
            };
            let st = self.lock_shard(shard_of(tag));
            let Some(entry) = st.entries.get(tag) else {
                continue;
            };
            let Some(pos) = entry.waiters.iter().position(|w| w.session == *session) else {
                continue;
            };
            let waiter = &entry.waiters[pos];
            let blocks = |other: SessionId, mode: LockMode| {
                Ok(other != *session && waiter.mode.conflicts_with(mode)?)
            };
            let mut wait = KeyWait {
                session: *session,
                key: key.clone(),
                mode: waiter.mode,
                since_unix_ms: waiter.since_unix_ms,
                holders: Vec::new(),
                ahead: Vec::new(),
            };
            for g in &entry.granted {
                if blocks(g.session, g.mode)? && !wait.holders.contains(&g.session) {
                    wait.holders.push(g.session);
                }
            }
            for w in entry.waiters.iter().take(pos) {
                if blocks(w.session, w.mode)? {
                    wait.ahead.push(w.session);
                }
            }
            waits.push(wait);
        }
        waits.sort_by_key(|w| w.session);
        Ok(waits)
    }

    pub fn blocking_sessions(&self, session: SessionId) -> Result<Vec<SessionId>> {
        let tag = {
            let aux = self.lock_aux();
            aux.waiting_on.get(&session).map(|(t, _)| t.clone())
        };
        let Some(tag) = tag else {
            return Ok(Vec::new());
        };
        let st = self.lock_shard(shard_of(&tag));
        let Some(entry) = st.entries.get(&tag) else {
            return Ok(Vec::new());
        };
        let Some(pos) = entry.waiters.iter().position(|w| w.session == session) else {
            return Ok(Vec::new());
        };
        let mode = entry.waiters[pos].mode;
        let mut out: BTreeSet<SessionId> = BTreeSet::new();
        for g in &entry.granted {
            if g.session != session && mode.conflicts_with(g.mode)? {
                out.insert(g.session);
            }
        }
        for w in entry.waiters.iter().take(pos) {
            if w.session != session && mode.conflicts_with(w.mode)? {
                out.insert(w.session);
            }
        }
        Ok(out.into_iter().collect())
    }
}
