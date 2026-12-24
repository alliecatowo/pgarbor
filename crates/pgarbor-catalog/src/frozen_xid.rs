//! `relfrozenxid` and `datfrozenxid`: how far VACUUM has frozen the rows of a relation and of a
//! database (PG `vac_update_relstats`, `vac_update_datfrozenxid`). `oldest` is the oldest
//! transaction id of the file, below which nothing is left to freeze.
use pgarbor_common::{Oid, Result};

use crate::model::{CatalogObject, RelKind, Relation};
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;

impl CatalogSnapshot {
    /// `relfrozenxid` of a relation with storage: what VACUUM, the last rewrite or an older running
    /// transaction at creation recorded, else the transaction that created it.
    pub fn relfrozenxid(&self, rel: &Relation, oldest: u64) -> u64 {
        match self.relation_stats(rel.oid).map_or(0, |s| s.frozen_xid) {
            0 => self.data().versions.created(rel.oid).xmin.max(oldest),
            recorded => recorded,
        }
    }

    /// `relfrozenxid` of the system catalogs of `database`.
    pub fn catalog_relfrozenxid(&self, database: Oid, oldest: u64) -> u64 {
        self.database(database).map_or(0, |d| d.catalog_frozen_xid).max(oldest)
    }

    /// `pg_database.datfrozenxid`: as the last VACUUM in the database left it.
    pub fn datfrozenxid(&self, database: Oid, oldest: u64) -> u64 {
        self.database(database).map_or(0, |d| d.frozen_xid).max(oldest)
    }

    /// What `datfrozenxid` of the connected database is now: the oldest `relfrozenxid` of its
    /// catalogs (`catalogs`) and its tables.
    pub fn oldest_relfrozenxid(&self, catalogs: u64, oldest: u64) -> u64 {
        self.user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
            .map(|r| self.relfrozenxid(r, oldest))
            .fold(catalogs, u64::min)
    }
}

impl CatalogTxn<'_> {
    /// Tables created from now on hold no row of a transaction before `xid` (PG `RecentXmin`).
    pub fn with_recent_xmin(mut self, xid: u64) -> Self {
        self.recent_xmin = Some(xid);
        self
    }

    /// An older transaction that is still running may write to a table created now, so `relfrozenxid`
    /// is its id and not the creator's (PG `heapam_relation_set_new_filelocator`). With none, the
    /// creator's id stands and nothing is recorded.
    pub(crate) fn record_new_storage_horizon(&mut self) -> Result<()> {
        for oid in std::mem::take(&mut self.new_storage) {
            let creator = self.data().versions.created(oid).xmin;
            if let Some(xid) = self.recent_xmin.filter(|&xid| xid < creator) {
                if self.data().relations.contains_key(&oid) {
                    self.update_stats(oid, |s| (s.frozen_xid, s.freeze_limit) = (xid, xid))?;
                }
            }
        }
        Ok(())
    }

    /// Record how far `database` is frozen. A database that is not a stored object keeps the
    /// file's oldest id.
    pub fn set_database_frozen_xids(&mut self, database: Oid, catalogs: u64, all: u64) -> Result<()> {
        let Some(old) = self.data().databases.get(&database) else { return Ok(()) };
        let mut new = old.clone();
        (new.catalog_frozen_xid, new.frozen_xid) = (catalogs, all);
        if new == *old {
            return Ok(());
        }
        self.put(CatalogObject::Database(new))
    }
}
