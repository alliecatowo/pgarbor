//! The relation a CREATE TABLE is about to make. PostgreSQL creates the table before it parses column
//! defaults and generation expressions, so they may name it (`'t'::regclass`).
use std::sync::{Mutex, MutexGuard, PoisonError};

use pgarbor_common::{Oid, Result};
use pgarbor_types::TypeId;

use crate::env::CatalogEnv;
use crate::model::StoredExpr;
use crate::model::relation::{Column, RelKind, Relation, ReplicaIdentity};
use crate::snapshot::core::CatalogSnapshot;

/// The OID of the row type of the pending table. No catalog object ever has it.
pub const PENDING_ROWTYPE: Oid = Oid::MAX - 1;
/// The OID the pending table has beside [`PENDING_ROWTYPE`].
pub const PENDING_TABLE: Oid = Oid::MAX - 2;
const PENDING_ARRAY: Oid = Oid::MAX - 3;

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

impl CatalogEnv {
    /// This environment with the table a CREATE TABLE is about to make, and so with its row type: PostgreSQL
    /// makes both (`heap_create_with_catalog`) before it parses the defaults, constraints and partition key,
    /// which may therefore hold values of that type. `columns` are name, type and collation.
    pub fn with_pending_table(&self, namespace: Oid, name: &str, columns: &[(String, TypeId, Oid)]) -> Result<CatalogEnv> {
        let mut data = self.snapshot().data().clone();
        let columns = columns
            .iter()
            .enumerate()
            .map(|(i, (name, type_id, collation))| Column::new(i as i16 + 1, name.clone(), *type_id, *collation))
            .collect();
        data.relations.insert(
            PENDING_TABLE,
            Relation {
                filenode: 0,
                detach_pending: false,
                had_subclass: false,
                had_index: false,
                had_trigger: false, unlisted: false,
                system_acls: Vec::new(),
                oid: PENDING_TABLE,
                name: name.to_string(),
                namespace,
                kind: RelKind::Table,
                owner: self.current_user(),
                persistence: Default::default(),
                on_commit: Default::default(),
                columns,
                rowtype: PENDING_ROWTYPE,
                array_type: PENDING_ARRAY,
                array_type_name: None,
                options: Vec::new(),
                acl: None,
                replica_identity: ReplicaIdentity::Default,
                row_security: false,
                force_row_security: false,
                toast: None,
                policies: Vec::new(),
                rules: Vec::new(),
                foreign: None,
                view: None,
                partition_key: None,
                partition_of: None,
                of_type: None,
                access_method: 0,
                inherits: Vec::new(),
                tablespace: 0,
            },
        );
        Ok(self.with_snapshot(CatalogSnapshot::build(self.snapshot().version(), data)?))
    }
}

/// `expr`, bound where its table's row type had the pending OID, depending on the type made for it.
pub(crate) fn name_row_type(mut expr: StoredExpr, rowtype: Oid) -> StoredExpr {
    expr.depends_on.iter_mut().filter(|d| d.oid == PENDING_ROWTYPE).for_each(|d| d.oid = rowtype);
    expr
}
