//! `relfrozenxid` and `datfrozenxid`: how far VACUUM has frozen the rows of a relation and of a
//! database (PG `vac_update_relstats`, `vac_update_datfrozenxid`). `oldest` is the oldest
//! transaction id of the file, below which nothing is left to freeze.
use pgarbor_common::{Oid, Result};

use crate::model::{CatalogObject, RelKind, Relation};
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;

impl CatalogSnapshot {
    /// `relfrozenxid` of a relation with storage: what VACUUM or the last rewrite recorded, else the
    /// transaction that created it.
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

    /// What `datfrozenxid` of the connected database `database` is now: the oldest `relfrozenxid`
    /// of its catalogs and its tables.
    pub fn oldest_relfrozenxid(&self, database: Oid, oldest: u64) -> u64 {
        self.user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
            .map(|r| self.relfrozenxid(r, oldest))
            .fold(self.catalog_relfrozenxid(database, oldest), u64::min)
    }
}

impl CatalogTxn<'_> {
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
