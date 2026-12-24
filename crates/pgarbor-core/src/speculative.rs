//! Speculative insertion (PG `SpeculativeInsertionLockAcquire` and `table_tuple_insert_speculative`):
//! `INSERT ... ON CONFLICT` writes its row and index entries before it knows that no one else has the
//! arbiter's key. Until it confirms or takes the writes back, it holds a speculative token. Another
//! session that meets one of the keys waits on the token, not on the transaction.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::locks::{LockScope, LockTag};
use crate::locks::mode::LockMode;
use crate::overlay::OverlayMark;
use crate::txn::Txn;
use crate::types::{AcquireResult, WaitPolicy};
use pgarbor_common::{Result, TxnId};

#[derive(Debug, Clone)]
struct Key {
    txn: TxnId,
    token: LockTag,
    /// The row behind the key, for a checker that computes the key of the row it found.
    row: Option<(u64, Arc<[u8]>)>,
}

/// The keys that unconfirmed insertions hold.
#[derive(Default, Debug)]
pub(crate) struct Speculations(Mutex<HashMap<LockTag, Key>>);

impl Speculations {
    fn map(&self) -> MutexGuard<'_, HashMap<LockTag, Key>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn key_taken(&self, key: LockTag, txn: TxnId, token: LockTag) {
        self.map().insert(key, Key { txn, token, row: None });
    }

    fn other(&self, key: &LockTag, txn: TxnId) -> Option<Key> {
        self.map().get(key).filter(|k| k.txn != txn).cloned()
    }

    pub(crate) fn forget_key(&self, key: &LockTag, txn: TxnId) {
        let mut map = self.map();
        if map.get(key).is_some_and(|k| k.txn == txn) {
            map.remove(key);
        }
    }
}

/// One unconfirmed insertion of this transaction.
#[derive(Debug)]
pub(crate) struct Speculation {
    mark: OverlayMark,
    pub(crate) token: LockTag,
    /// The key locks taken since it began.
    pub(crate) keys: Vec<Vec<u8>>,
}

impl Txn {
    /// Take a speculative token: what is written from here on can be taken back.
    pub fn speculative_begin(&mut self) -> Result<()> {
        self.check_not_failed()?;
        self.speculative_count = self.speculative_count.wrapping_add(1);
        let token = LockTag::SpeculativeToken {
            branch: self.branch(),
            database: self.database(),
            xid: self.request_xid().0,
            token: self.speculative_count,
        };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().acquire(&self.session, scope, &token, LockMode::Exclusive, WaitPolicy::Block, &self.limits)?;
        self.overlay.set_logging(true)?;
        self.speculative.push(Speculation { mark: self.overlay.mark(), token, keys: Vec::new() });
        Ok(())
    }

    /// Show the row behind `key`, which the current speculative insertion has just written.
    pub fn speculative_row(&mut self, key: &[u8], rowid: u64, row: Vec<u8>) {
        let tag = self.key_tag(key);
        if let Some(k) = self.engine.speculative.map().get_mut(&tag).filter(|k| k.txn == self.id) {
            k.row = Some((rowid, row.into()));
        }
    }

    /// Confirm the current speculative insertion (`keep`), or take back its writes and the key locks
    /// it took. Its other locks stay, as in PostgreSQL. Either way the token is given up, which wakes
    /// its waiters.
    pub fn speculative_end(&mut self, keep: bool) -> Result<()> {
        let Some(spec) = self.speculative.pop() else {
            return Err(crate::error::internal("no speculative insertion to end"));
        };
        let rolled_back = if keep { Ok(()) } else { self.overlay.rollback_to(spec.mark) };
        for key in &spec.keys {
            let tag = self.key_tag(key);
            self.engine.speculative.forget_key(&tag, self.id);
        }
        if !keep {
            for key in &spec.keys {
                self.release_key(key)?;
            }
        } else if let Some(outer) = self.speculative.last_mut() {
            outer.keys.extend(spec.keys);
        }
        if self.speculative.is_empty() && self.savepoints.is_empty() {
            self.overlay.set_logging(false)?;
        }
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        self.engine.locks().release_one(self.session.id, scope, &spec.token, LockMode::Exclusive)?;
        rolled_back
    }

    /// If another transaction holds `key` for a speculative insertion, wait until that one has
    /// confirmed or taken back its row, and return true.
    pub fn wait_for_speculative(&mut self, key: &[u8]) -> Result<bool> {
        let Some(held) = self.engine.speculative.other(&self.key_tag(key), self.id) else { return Ok(false) };
        let scope = LockScope::Transaction { txn: self.id, subxact: self.current_subxact() };
        let locks = self.engine.locks();
        let got = locks.acquire(&self.session, scope, &held.token, LockMode::Share, WaitPolicy::Block, &self.limits)?;
        if got != AcquireResult::NotAvailable {
            locks.release_one(self.session.id, scope, &held.token, LockMode::Share)?;
        }
        Ok(true)
    }

    /// The rows other unfinished transactions have shown behind `key`, as `(rowid, row)`.
    pub fn rows_behind_key(&self, key: &[u8]) -> Vec<(u64, Arc<[u8]>)> {
        let mut rows = self.announced_by_others(key);
        rows.extend(self.engine.speculative.other(&self.key_tag(key), self.id).and_then(|k| k.row));
        rows
    }
}
