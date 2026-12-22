//! Rights that PostgreSQL checks while it looks up the target of a utility statement, before the statement's other
//! checks (`RangeVarCallbackForAlterRelation`, `RangeVarCallbackMaintainsTable`, `check_object_ownership`).
use pgarbor_catalog::model::ObjectAddress;
use pgarbor_catalog::ownership::{self, Written};
use pgarbor_common::{Oid, Result};

use super::context::Binder;

/// 42501 unless the current user owns `addr`; the error names it as `written`, if given.
pub(super) fn require_owner(b: &Binder, addr: &ObjectAddress, written: Option<Written>) -> Result<()> {
    b.depends_on_role.set(true);
    ownership::require(b.env, addr, written)
}

/// 42501 unless the current user may MAINTAIN the table `target`, or the table of the index `target`.
pub(super) fn require_maintain(b: &Binder, target: Oid) -> Result<()> {
    b.depends_on_role.set(true);
    ownership::require_maintain(b.env, target)
}
