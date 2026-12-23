//! SECURITY LABEL on one object, after the provider lookup (PG `ExecSecLabelStmt`): the owner
//! check (`check_object_ownership`, with comments' pinned-object rule), the provider's veto, then
//! the provider's label row (`SetSecurityLabel`). A NULL label removes the row.
//! Amendment: `contracts/amendments/pgarbor-catalog-seclabel.md`.
use crate::model::*;
use crate::ownership;
use crate::seclabel::LabelProvider;
use crate::txn::CatalogTxn;
use pgarbor_common::{PgError, Result, SqlState};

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
        (provider.check)(addr, label)?;
        let key = SecLabelKey { target, provider: provider.name.clone() };
        self.set_seclabel(&key, label)
    }
}
