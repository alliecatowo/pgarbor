//! `pg_export_snapshot()` and `SET TRANSACTION SNAPSHOT` (PG `ExportSnapshot`, `ImportSnapshot`).
//! PostgreSQL passes a snapshot on in a file that lives as long as the exporting transaction; here
//! every session is in this process, so the engine keeps the exported snapshots in memory.
use crate::txn::{Txn, TxnSnapshot, XidSnapshot};
use crate::types::IsolationLevel;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState, TxnId};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Debug)]
struct Exported {
    exporter: TxnId,
    branch: BranchId,
    /// Branch generation: a snapshot does not outlive a reset of its branch.
    generation: u64,
    database: Oid,
    serializable: bool,
    read_only: bool,
    snapshot: TxnSnapshot,
    xids: XidSnapshot,
    /// The oldest transaction id whose start the snapshot may predate: rows that it can still see are
    /// remembered as for a transaction of that id.
    horizon: u64,
}

/// Snapshots of running transactions, by identifier.
#[derive(Debug, Default)]
pub(crate) struct ExportedSnapshots {
    state: Mutex<Snapshots>,
}

#[derive(Debug, Default)]
struct Snapshots {
    by_id: HashMap<String, Exported>,
    /// The horizons of the running transactions that imported a snapshot.
    importers: HashMap<TxnId, u64>,
}

impl ExportedSnapshots {
    fn lock(&self) -> MutexGuard<'_, Snapshots> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Transaction `txn` ended.
    pub(crate) fn forget(&self, txn: TxnId) {
        let mut state = self.lock();
        state.by_id.retain(|_, e| e.exporter != txn);
        state.importers.remove(&txn);
    }

    /// The oldest horizon of an exported or imported snapshot.
    pub(crate) fn horizon(&self) -> Option<u64> {
        let state = self.lock();
        state.by_id.values().map(|e| e.horizon).chain(state.importers.values().copied()).min()
    }
}

fn unsupported(message: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)
}

impl Txn {
    /// Let other transactions import the current snapshot until this one ends. Returns its identifier.
    pub fn export_snapshot(&mut self) -> Result<String> {
        if !self.savepoints.is_empty() {
            return Err(PgError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "cannot export a snapshot from a subtransaction",
            ));
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return Err(crate::error::internal("a snapshot is exported before one was taken"));
        };
        self.exported_snapshots += 1;
        // The virtual transaction id and a number, as in PG.
        let id = format!("{:08X}-{:08X}-{}", self.session.id.0, self.id.0, self.exported_snapshots);
        let imported = self.engine.exported.lock().importers.get(&self.id).copied();
        let exported = Exported {
            horizon: imported.map_or(self.id.0, |h| h.min(self.id.0)),
            exporter: self.id,
            branch: self.branch,
            generation: self.generation,
            database: self.database,
            serializable: self.isolation == IsolationLevel::Serializable,
            read_only: self.read_only,
            snapshot,
            xids: self.xid_snapshot().seen_by_others(self.xid.map(|x| x.0)),
        };
        // Storage changes are kept for it: an importer may read a relation this transaction never touched.
        self.engine.storage_changes.keep_since(self.id, exported.snapshot.commit_seq);
        self.engine.exported.lock().by_id.insert(id.clone(), exported);
        Ok(id)
    }

    /// Whether this transaction exported a snapshot.
    pub fn has_exported_snapshots(&self) -> bool {
        self.exported_snapshots > 0
    }

    /// Read what the transaction that exported `id` reads. The caller checked that nothing took a
    /// snapshot yet and that this transaction keeps one snapshot.
    pub fn import_snapshot(&mut self, id: &str) -> Result<()> {
        // PG ImportSnapshot: the identifier is only upper-case hex digits and dashes, checked before the
        // file is opened. An empty one opens the export directory itself, which cannot be read (XX000).
        if id.is_empty() {
            return Err(PgError::internal("could not read file \"pg_snapshots/\": Success"));
        }
        if !id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'F' | b'-')) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid snapshot identifier: \"{id}\"")));
        }
        let found = {
            let mut exported = self.engine.exported.lock();
            let found = exported.by_id.get(id).cloned();
            // While the exporter is still listed, and so keeps the changes this transaction has to know.
            if let Some(found) = &found {
                self.engine.storage_changes.keep_since(self.id, found.snapshot.commit_seq);
                exported.importers.insert(self.id, found.horizon);
            }
            found
        };
        let Some(found) = found.filter(|e| e.branch == self.branch && e.generation == self.generation) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("snapshot \"{id}\" does not exist")));
        };
        let serializable = self.isolation == IsolationLevel::Serializable;
        if serializable && !found.serializable {
            return Err(unsupported(
                "a serializable transaction cannot import a snapshot from a non-serializable transaction",
            ));
        }
        if serializable && found.read_only && !self.read_only {
            return Err(unsupported(
                "a non-read-only serializable transaction cannot import a snapshot from a read-only transaction",
            ));
        }
        if found.database != self.database {
            return Err(unsupported("cannot import a snapshot from a different database"));
        }
        let snapshot = if serializable {
            if self.read_only && self.deferrable {
                return Err(unsupported("a snapshot-importing transaction must not be READ ONLY DEFERRABLE"));
            }
            // The exporter still runs, so the tracker kept every transaction that overlaps it.
            self.engine.ssi().begin(self, || Ok(found.snapshot.clone()))?
        } else {
            found.snapshot
        };
        self.snapshot = Some(snapshot);
        self.xid_snapshot = Some(found.xids);
        Ok(())
    }
}
