//! Whether row-level security applies to a relation (PG `check_enable_rls`).

use crate::acl::RoleGraph;
use crate::env::CatalogEnv;
use crate::model::{RelKind, Relation};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};

/// `rel` has row-level security, for the roles it applies to.
pub fn secured(rel: &Relation) -> bool {
    rel.oid >= FIRST_NORMAL_OID && rel.row_security && matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable)
}

/// Whether policies apply to `rel` for role `user`, whatever `row_security` says.
pub fn enabled(env: &CatalogEnv, rel: &Relation, user: Oid) -> Result<bool> {
    if !secured(rel) {
        return Ok(false);
    }
    let snap = env.snapshot();
    if snap.role(user).is_some_and(|r| r.superuser || r.bypass_rls) {
        return Ok(false);
    }
    let owner = RoleGraph::build(snap, env.database())?.has_privs_of_role(user, rel.owner)?;
    Ok(!owner || rel.force_row_security)
}
