//! Advisory locks of statements that are run again (amendment pgarbor-restart-01).
//!
//! PostgreSQL runs such a statement once. An attempt given up leaves the session holding what its calls
//! locked, and without what they released, both of which the next attempt's calls then account for. The
//! `balance` of a key is how many more times the session holds it than PostgreSQL would:
//!
//! * above zero, the next lock call is handed one of those instead of taking another;
//! * below zero, the next unlock call is told it released a lock, as the abandoned one did;
//! * what remains when the statement ends is released, or taken again. A lock that cannot be had is still owed
//!   and is asked for again when a later statement ends.
//!
//! The session reads its own locks in `pg_locks` as PostgreSQL would count them.
//!
//! A balance never claims a lock that is not held: a lock an attempt took and released is gone, so the next
//! attempt takes it again and waits like any other request.

use crate::locks::mode::LockMode;
use crate::locks::table::LockScope;
use crate::locks::tag::LockTag;
use crate::types::SubXactId;
use pgarbor_common::TxnId;
use std::collections::HashMap;

pub(crate) type Key = (LockTag, LockMode, LockScope);

#[derive(Debug, Default)]
pub struct Balance {
    pub(crate) keys: HashMap<Key, i64>,
    /// What the calls of open attempts did: +1 for a lock, -1 for a release.
    pub(crate) calls: Vec<(Key, i64)>,
    /// The running statement gave an attempt up: it waits for what that released.
    pub(crate) gave_up: bool,
}

impl Balance {
    pub(crate) fn get(&self, key: &Key) -> i64 {
        self.keys.get(key).copied().unwrap_or(0)
    }

    pub(crate) fn add(&mut self, key: Key, n: i64) {
        if n == 0 {
            return;
        }
        let at = self.keys.entry(key);
        match at {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                *e.get_mut() += n;
                if *e.get() == 0 {
                    e.remove();
                }
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(n);
            }
        }
    }

    /// The calls since `from` did not happen for PostgreSQL, while the locks stay as they are.
    pub(crate) fn rewind(&mut self, from: usize) {
        self.gave_up = true;
        for (key, delta) in self.calls.split_off(from.min(self.calls.len())) {
            self.add(key, delta);
        }
    }

    /// Transaction-level locks of `txn` with a level `>= from` were moved to `into`, or released (`None`).
    pub(crate) fn levels_ended(&mut self, txn: TxnId, from: SubXactId, into: Option<SubXactId>) {
        let ended = |key: &Key| matches!(key.2, LockScope::Transaction { txn: x, subxact } if x == txn && subxact >= from);
        let target = |key: &Key, into| (key.0.clone(), key.1, LockScope::Transaction { txn, subxact: into });
        let moved: Vec<(Key, i64)> = self.keys.iter().filter(|(k, _)| ended(k)).map(|(k, n)| (k.clone(), *n)).collect();
        for (key, n) in moved {
            self.keys.remove(&key);
            if let Some(into) = into {
                self.add(target(&key, into), n);
            }
        }
        // The calls keep their places: attempts remember how many there were.
        for (key, delta) in self.calls.iter_mut().filter(|(k, _)| ended(k)) {
            match into {
                Some(into) => *key = target(key, into),
                None => *delta = 0,
            }
        }
    }
}
