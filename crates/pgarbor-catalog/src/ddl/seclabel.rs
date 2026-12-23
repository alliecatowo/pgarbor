//! SECURITY LABEL on one object, after the provider lookup (PG `ExecSecLabelStmt`): the owner
//! check (`check_object_ownership`, with comments' pinned-object rule), the provider's veto, then
//! the provider's label row (`SetSecurityLabel`). A NULL label removes the row.
//! Amendment: `contracts/amendments/pgarbor-catalog-seclabel.md`.
use crate::ddl::alter_table::kind_plural;
use crate::model::*;
use crate::ownership;
use crate::seclabel::LabelProvider;
use crate::txn::CatalogTxn;
use pgarbor_common::{PgError, Result, SqlState};

/// The columns of a sequence, in PG's attribute order (`last_value`, `log_cnt`, `is_called`).
pub const SEQUENCE_COLUMNS: [&str; 3] = ["last_value", "log_cnt", "is_called"];

impl CatalogTxn<'_> {
    pub fn security_label(&mut self, addr: &ObjectAddress, provider: &LabelProvider, label: Option<&str>) -> Result<()> {
        let target = Self::description_key_for(addr).ok_or_else(|| {
            PgError::new(SqlState::WRONG_OBJECT_TYPE, "security labels are not supported for this type of object")
        })?;
        self.require_owner(addr)?;
        let snap = self.snapshot()?;
        if addr.is_pinned() && addr.class != ObjClass::Role && !self.current_is_superuser(&snap) {
            return Err(ownership::not_owner(&self.env()?, addr, None)?);
        }
        // Columns: only relations that have columns PG dumps labels for (PG `ExecSecLabelStmt`).
        if addr.is_column() {
            if let Some((_, name, kind)) = snap.class_identity(addr.oid) {
                let allowed = matches!(
                    kind,
                    RelKind::Table | RelKind::PartitionedTable | RelKind::View | RelKind::MatView | RelKind::CompositeType | RelKind::ForeignTable
                );
                if !allowed {
                    return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot set security label on relation \"{name}\""))
                        .with_detail(format!("This operation is not supported for {}.", kind_plural(kind))));
                }
            }
        }
        (provider.check)(addr, label)?;
        let key = SecLabelKey { target, provider: provider.name.clone() };
        self.set_seclabel(&key, label)
    }
}
