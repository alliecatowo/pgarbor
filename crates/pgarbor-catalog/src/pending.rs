//! The relation a CREATE TABLE is about to make. PostgreSQL creates the table before it parses column
//! defaults and generation expressions, so they may name it (`'t'::regclass`).
use std::sync::{Mutex, MutexGuard, PoisonError};

use pgarbor_common::Oid;

use crate::env::CatalogEnv;

/// The OID a `regclass` constant naming the pending relation holds. No catalog object ever has it.
pub const PENDING_RELATION: Oid = Oid::MAX;

#[derive(Debug, Default)]
pub(crate) struct PendingSlot(Mutex<Option<(Oid, String)>>);

impl PendingSlot {
    pub(crate) fn get(&self) -> Option<(Oid, String)> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<(Oid, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Clone for PendingSlot {
    fn clone(&self) -> PendingSlot {
        PendingSlot(Mutex::new(self.get()))
    }
}

/// Forgets the pending relation when dropped.
#[must_use]
pub struct PendingRelation<'a>(&'a CatalogEnv);

impl Drop for PendingRelation<'_> {
    fn drop(&mut self) {
        *self.0.pending.lock() = None;
    }
}

impl CatalogEnv {
    /// Let `namespace.name` resolve to [`PENDING_RELATION`] while the returned guard lives.
    pub fn pending_relation(&self, namespace: Oid, name: &str) -> PendingRelation<'_> {
        *self.pending.lock() = Some((namespace, name.to_string()));
        PendingRelation(self)
    }
}
