//! Sequence SQL operations: `nextval`, `setval`, `currval`, `lastval`, `read_state`, and DDL hooks.
use super::{
    check_branch_generation, detached_state, keep_detached, load_from_head, lock_session, mini_commit,
    overlay_state, record_advance, SeqCacheKey, SeqEntry, SequenceStore,
};
use crate::attempt::SequenceCall;
use crate::sequence::state::{self, seq_key, SequenceParams, SequenceState};
use crate::txn::Txn;
use pgarbor_common::{KvWrite, RelId, Result};
use std::sync::Arc;

impl Txn {
    /// From now on `nextval` and `setval` in this transaction work on private copies of the
    /// sequences, which are discarded with it. For replaying rows whose sequence use has already
    /// happened, where only [`super::SequenceMerge`] may move a sequence.
    pub fn detach_sequences(&mut self) {
        self.detached_sequences.get_or_insert_with(Default::default);
    }
}

/// Whether the state of `relid` is one that the statement's attempt wrote and still sees: abandoning the attempt
/// discards it, so what is drawn from it is not remembered.
fn discarded_with_attempt(txn: &Txn, relid: RelId) -> Result<bool> {
    Ok(txn.sequence_rewritten(relid) && overlay_state(txn, relid)?.is_some())
}

/// `nextval(regclass)`.
pub fn nextval(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<i64> {
    let discarded = discarded_with_attempt(txn, relid)?;
    let repeated = match discarded {
        true => None,
        false => txn.repeat_sequence_call(relid, |c| matches!(c, SequenceCall::Next(_))),
    };
    if let Some(SequenceCall::Next(value)) = repeated {
        let skey = (txn.database, relid);
        let mut s = lock_session(txn);
        s.last.insert(skey, value);
        s.lastval = Some(skey);
        return Ok(value);
    }
    let value = advance(txn, relid, params)?;
    if !discarded {
        txn.record_sequence_call(relid, SequenceCall::Next(value));
    }
    Ok(value)
}

fn advance(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<i64> {
    txn.check_not_failed()?;
    // The caller sets `temp_writes` for a temporary sequence, which read-only transactions may advance.
    if !txn.temp_writes {
        txn.check_writable("nextval()")?;
    }
    let skey = (txn.database, relid);

    if let Some(cur) = detached_state(txn, relid)? {
        let adv = state::advance(&cur, params, false)?;
        keep_detached(txn, relid, adv.state);
        let mut s = lock_session(txn);
        s.last.insert(skey, adv.value);
        s.lastval = Some(skey);
        return Ok(adv.value);
    }

    let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
    // Session CACHE range first: no shared sequence state involved unless a pending ceiling exists.
    let cached_hit = {
        let mut guard = lock_session(txn);
        let s = &mut *guard;
        if s.cached_at.get(&skey).is_some_and(|at| *at != txn.engine.sequences().revocation(&ckey)) {
            s.cached.remove(&skey);
        }
        let popped = s.cached.get_mut(&skey).and_then(|q| q.pop_front());
        if let Some(v) = popped {
            s.last.insert(skey, v);
            s.lastval = Some(skey);
        }
        popped
    };
    if let Some(v) = cached_hit {
        // If this cached value is still backed by a `pending_persist` ceiling (e.g. the previous
        // transaction that populated `cached` rolled back), mark `pending_txn` on this transaction
        // so committing it persists the ceiling before returning.
        if txn.engine.sequences().has_any_pending() {
            let has_pending = txn
                .engine
                .sequences()
                .lock_entries()
                .get(&ckey)
                .is_some_and(|e| e.pending_persist.is_some());
            if has_pending {
                lock_session(txn).pending_txn = Some(txn.id);
            }
        }
        return Ok(v);
    }

    // Sequence created or restarted by this very transaction: its state lives in the overlay.
    if let Some(cur) = overlay_state(txn, relid)? {
        let adv = state::advance(&cur, params, false)?;
        txn.overlay.put_unlogged(&seq_key(relid), &adv.state.encode()?)?;
        record_advance(txn, skey, &adv, false, txn.engine.sequences().revocation(&ckey));
        return Ok(adv.value);
    }

    let engine = Arc::clone(&txn.engine);
    let (adv, has_pending, revocation) = {
        let mut entries = engine.sequences().lock_entries();
        let (cur, prev_pending, force_log) = match entries.get(&ckey) {
            Some(e) => (e.state, e.pending_persist, false),
            None => (load_from_head(&engine, &ckey.branch, ckey.database, relid)?, None, true),
        };
        let adv = state::advance(&cur, params, force_log)?;
        let pending_persist = if adv.persist.is_some() {
            // Check branch liveness/generation before handing out values; durability is deferred
            // to the next commit on (branch, database) (no mini-commit fsync per 32 nextvals).
            check_branch_generation(&engine, &ckey.branch, txn.generation, ckey.database)?;
            adv.persist
        } else {
            prev_pending
        };
        let has_pending = pending_persist.is_some();
        entries.insert(ckey, SeqEntry { state: adv.state, pending_persist });
        if has_pending {
            engine.sequences().mark_pending();
        }
        // Read under `entries`, so a merge cannot fall between the reservation and this count.
        (adv, has_pending, engine.sequences().revocation(&ckey))
    };
    record_advance(txn, skey, &adv, has_pending, revocation);
    Ok(adv.value)
}

/// `setval(regclass, bigint [, boolean])`; returns `value`.
pub fn setval(txn: &mut Txn, relid: RelId, params: &SequenceParams, value: i64, is_called: bool) -> Result<i64> {
    txn.check_not_failed()?;
    // The caller sets `temp_writes` for a temporary sequence, which read-only transactions may advance.
    if !txn.temp_writes {
        txn.check_writable("setval()")?;
    }
    let new_state = state::validate_setval(params, value, is_called)?;
    let skey = (txn.database, relid);

    let call = SequenceCall::Set { value, is_called };
    // An abandoned attempt that set it has moved it on since: that is not set back.
    let discarded = discarded_with_attempt(txn, relid)?;
    let repeated = !discarded && txn.repeat_sequence_call(relid, |c| c == call).is_some();
    if !repeated && detached_state(txn, relid)?.is_some() {
        keep_detached(txn, relid, new_state);
    } else if repeated {
    } else if overlay_state(txn, relid)?.is_some() {
        txn.overlay.put_unlogged(&seq_key(relid), &new_state.encode()?)?;
    } else {
        let engine = Arc::clone(&txn.engine);
        let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
        let mut entries = engine.sequences().lock_entries();
        // The sequence must exist durably before we write its key.
        if !entries.contains_key(&ckey) {
            load_from_head(&engine, &ckey.branch, ckey.database, relid)?;
        }
        let pending = SequenceStore::pending_for(&entries, &ckey.branch, ckey.database, &[relid]);
        mini_commit(&engine, &ckey.branch, txn.generation, ckey.database, (relid, new_state), &pending)?;
        engine.sequences().clear_pending(&mut entries, &ckey.branch, ckey.database, &pending);
        entries.insert(ckey, SeqEntry { state: new_state, pending_persist: None });
        engine.sequences().refresh_has_any_pending(&entries);
    }

    if !repeated && !discarded {
        txn.record_sequence_call(relid, call);
    }
    let mut guard = lock_session(txn);
    let s = &mut *guard;
    s.cached.remove(&skey);
    if is_called {
        s.last.insert(skey, value);
    }
    // setval sets this sequence's currval only; lastval() keeps naming the last nextval() sequence.
    Ok(value)
}

/// `currval(regclass)`: session memory only; absent → `state::currval_undefined(name)`.
pub fn currval(txn: &Txn, relid: RelId, name: &str) -> Result<i64> {
    let s = lock_session(txn);
    match s.last.get(&(txn.database, relid)) {
        Some(v) => Ok(*v),
        None => Err(state::currval_undefined(name)),
    }
}

/// `lastval()`: the sequence and its value from session memory; absent → `state::lastval_undefined()`.
/// The caller checks that the sequence still exists.
pub fn lastval(txn: &Txn) -> Result<(RelId, i64)> {
    let s = lock_session(txn);
    match s.lastval.and_then(|k| s.last.get(&k).map(|v| (k.1, *v))) {
        Some(last) => Ok(last),
        None => Err(state::lastval_undefined()),
    }
}

/// Visible state for `SELECT * FROM seq`: overlay (created in txn) → cached entry → latest head;
/// missing everywhere → XX000 `sequence state for relation <oid> is missing`.
pub fn read_state(txn: &Txn, relid: RelId) -> Result<SequenceState> {
    if let Some(st) = overlay_state(txn, relid)? {
        return Ok(st);
    }
    let ckey = SeqCacheKey { branch: txn.branch, database: txn.database, relid };
    {
        let entries = txn.engine.sequences().lock_entries();
        if let Some(e) = entries.get(&ckey) {
            return Ok(e.state);
        }
    }
    load_from_head(&txn.engine, &ckey.branch, ckey.database, relid)
}

/// CREATE SEQUENCE: transactional initial state (module docs).
pub fn create(txn: &mut Txn, relid: RelId, params: &SequenceParams) -> Result<()> {
    let bytes = SequenceState::initial(params.start).encode()?;
    txn.kv("CREATE SEQUENCE").put(&seq_key(relid), &bytes)?;
    txn.note_sequence_rewritten(relid);
    Ok(())
}

/// ALTER SEQUENCE ... RESTART [WITH v]: transactional (module docs).
pub fn restart(txn: &mut Txn, relid: RelId, value: i64) -> Result<()> {
    let bytes = SequenceState::initial(value).encode()?;
    txn.kv("ALTER SEQUENCE").put(&seq_key(relid), &bytes)?;
    txn.note_sequence_rewritten(relid);
    // PG forgets this session's unused cached numbers on RESTART.
    let skey = (txn.database, relid);
    lock_session(txn).cached.remove(&skey);
    Ok(())
}

/// DROP SEQUENCE: transactional delete of the state key.
pub fn drop(txn: &mut Txn, relid: RelId) -> Result<()> {
    txn.kv("DROP SEQUENCE").delete(&seq_key(relid)).map(|_| ())
}
