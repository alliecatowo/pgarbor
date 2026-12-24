//! The two schemas of a session's temporary relations: `pg_temp_N` and, for their TOAST relations,
//! `pg_toast_temp_N` (PG `InitTempTableNamespace`), N being the session number.

use crate::builtin::PG_TOAST_NAMESPACE;
use crate::model::{CatalogObject, Namespace};
use crate::search_path::TEMP_NAMESPACE_BASE;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, Result};

/// Distance from the OID of a temporary schema to that of its TOAST schema.
const TOAST_OFFSET: Oid = 0x4000_0000;

/// The TOAST schema that goes with the temporary schema `namespace`.
pub fn toast_namespace_of_temp(namespace: Oid) -> Oid {
    namespace.wrapping_add(TOAST_OFFSET)
}

/// Whether `namespace` holds TOAST relations.
pub fn is_toast_namespace(namespace: Oid) -> bool {
    namespace == PG_TOAST_NAMESPACE || namespace >= TEMP_NAMESPACE_BASE + TOAST_OFFSET
}

impl CatalogTxn<'_> {
    pub(crate) fn create_temp_schemas(&mut self, namespace: Oid) -> Result<()> {
        let number = namespace.wrapping_sub(TEMP_NAMESPACE_BASE);
        let owner = crate::builtin::BOOTSTRAP_SUPERUSER;
        for (oid, prefix) in [(namespace, "pg_temp"), (toast_namespace_of_temp(namespace), "pg_toast_temp")] {
            let name = format!("{prefix}_{number}");
            self.put(CatalogObject::Namespace(Namespace { oid, name, owner, acl: None }))?;
        }
        Ok(())
    }
}
