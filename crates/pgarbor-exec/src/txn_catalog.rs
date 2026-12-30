use pgarbor_catalog::model::{CatalogObject, ObjKind};
use pgarbor_catalog::persist::codec::decode_object;
use pgarbor_catalog::persist::keys::CatalogKey;
use pgarbor_common::{KvIter, KvRead, KvWrite, Oid, PgError, Result};

use super::ExecTxn;

/// `CatalogStore` (= `KvWrite + OidSource`) over an [`ExecTxn`]: what `CatalogTxn::begin` needs
/// (catalog amendment 02). OIDs come from [`ExecTxn::alloc_oid`] seeded by
/// `pgarbor_catalog::persist::oid_seed`.
// CONTRACT
pub struct ExecCatalogStore<'a> {
    pub txn: &'a mut dyn ExecTxn,
    /// This store holds the lock of the shared catalogs.
    shared_locked: bool,
    /// This store has written a row.
    wrote: bool,
}

impl<'a> ExecCatalogStore<'a> {
    pub fn new(txn: &'a mut dyn ExecTxn) -> ExecCatalogStore<'a> {
        ExecCatalogStore { txn, shared_locked: false, wrote: false }
    }

    /// Take the shared-catalog lock before the first shared row is written. A statement that must
    /// start again does so only while it has written nothing: the retry does not undo rows. One that
    /// writes local rows first locks up front (`ddl_driver::run_shared_ddl`).
    fn before_write(&mut self, key: &[u8]) -> Result<()> {
        if pgarbor_common::shared_keys::is_shared_key(key) {
            self.take_shared_lock()?;
        }
        self.wrote = true;
        Ok(())
    }

    fn take_shared_lock(&mut self) -> Result<()> {
        if self.shared_locked {
            return Ok(());
        }
        self.txn.lock_shared_ddl().map_err(|e| {
            if self.wrote && crate::error::is_catalog_retry(&e) {
                PgError::internal("tuple concurrently updated")
            } else {
                e
            }
        })?;
        self.shared_locked = true;
        Ok(())
    }
}

impl KvRead for ExecCatalogStore<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // ANALYZE writes statistics without the lock of the schema: the row can be newer than the snapshot.
        if pgarbor_common::stats_keys::is_stats_row_key(key) {
            let at = std::ops::Bound::Included(key);
            return Ok(self.txn.latest_scan_vec(at, at, 1)?.pop().map(|(_, value)| value));
        }
        self.txn.get(key)
    }
    fn committed_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.txn.committed_get(key)
    }
    fn scan<'b>(&'b self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'b>> {
        self.txn.scan(lower, upper)
    }
    fn visit_range(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.txn.visit_range(lower, upper, f)
    }
    fn scan_rev<'b>(&'b self, lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Result<KvIter<'b>> {
        self.txn.scan_rev(lower, upper)
    }
}

/// `relname` and `relnamespace` of the record of a relation.
fn class_name(object: &CatalogObject) -> Option<(&str, Oid)> {
    match object {
        CatalogObject::Relation(r) => Some((&r.name, r.namespace)),
        CatalogObject::Index(i) => Some((&i.name, i.namespace)),
        CatalogObject::Sequence(s) => Some((&s.name, s.namespace)),
        _ => None,
    }
}

impl KvWrite for ExecCatalogStore<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.before_write(key)?;
        // Whoever writes statistics holds the lock of the table; the row itself is not locked, so one that
        // changed since the snapshot is no serialization failure.
        if pgarbor_common::stats_keys::is_stats_key(key) {
            return self.txn.put_fresh(key, value);
        }
        // The record of a relation is its `pg_class` row: a change that leaves its OID, name and schema,
        // the columns of the unique indexes, does not wait for FOR KEY SHARE (PG `heap_update`).
        match pgarbor_catalog::persist::keys::decode_key(key) {
            Ok(CatalogKey::Object(kind @ (ObjKind::Relation | ObjKind::Index | ObjKind::Sequence), _)) => {
                if let Some(old) = self.txn.get(key)? {
                    let old = decode_object(kind, key, &old)?;
                    let new = decode_object(kind, key, value)?;
                    if class_name(&old) != class_name(&new) {
                        return self.txn.put(key, value);
                    }
                }
                self.txn.put_no_key_update(key, value)
            }
            _ => self.txn.put(key, value),
        }
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.before_write(key)?;
        if pgarbor_common::stats_keys::is_stats_row_key(key) {
            let existed = self.get(key)?.is_some();
            self.txn.delete_fresh(key)?;
            return Ok(existed);
        }
        self.txn.delete(key)
    }
}

impl pgarbor_catalog::OidSource for ExecCatalogStore<'_> {
    fn lock_shared(&mut self) -> Result<()> {
        self.take_shared_lock()
    }
    fn next_oid(&mut self) -> Result<Oid> {
        self.txn.alloc_oid(&|kv| pgarbor_catalog::persist::oid_seed(kv))
    }
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        self.txn.next_attribute_version(above)
    }
}
