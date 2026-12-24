//! Who may see the statistics of a table, and which estimator a user's operator has.
//!
//! PG `statistic_proc_security_check`: a function that is not leakproof is shown the values of a column only if
//! the user who scans the table may read them (the view's owner for a table in a view).

use pgarbor_catalog::acl::{effective_acl, privilege_mask, AclObject, RoleGraph};
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_sql::ir::OpRef;

/// One scan of a table: the role it reads as (`None`: the current one) and whether row security applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatReader {
    pub table: Oid,
    pub check_as: Option<Oid>,
    pub secured: bool,
}

/// Whether every scan of `table` may read `attnum` of all its rows; an expression (negative number) needs
/// `SELECT` on the whole table. A table no scan was noted for is read as the current user.
pub(super) fn readable(env: &CatalogEnv, readers: &[StatReader], table: Oid, attnum: i16) -> bool {
    let current = StatReader { table, check_as: None, secured: false };
    let mut noted = readers.iter().filter(|r| r.table == table).peekable();
    if noted.peek().is_none() {
        return may_read(env, &current, attnum);
    }
    noted.all(|r| may_read(env, r, attnum))
}

/// An error in a stored ACL counts as no permission: the statistics then stay unused.
fn may_read(env: &CatalogEnv, reader: &StatReader, attnum: i16) -> bool {
    let snap = env.snapshot();
    let Some(rel) = snap.relation(reader.table) else { return false };
    let user = reader.check_as.unwrap_or_else(|| env.current_user());
    if reader.secured {
        return false;
    }
    let Ok(graph) = RoleGraph::build(snap, env.database()) else { return false };
    if graph.is_superuser(user) || graph.predefined_data_privileges(user) & acl_mode::SELECT != 0 {
        return true;
    }
    let grants = |object: AclObject, acl| {
        effective_acl(object, rel.owner, acl)
            .and_then(|acl| privilege_mask(&graph, user, rel.owner, &acl, acl_mode::SELECT, false))
            .is_ok_and(|mask| mask != 0)
    };
    if grants(AclObject::Table, rel.acl.as_ref()) {
        return true;
    }
    matches!(rel.column_acl(attnum), Some((_, Some(granted))) if grants(AclObject::Column, Some(granted)))
}

/// The comparison a user's operator is estimated as, by its `RESTRICT` function: the name of the built-in
/// operator with the same estimator, `None` for an operator without one. Other operators keep their name.
pub(super) fn estimated_as<'o>(env: &CatalogEnv, op: &'o OpRef) -> Option<&'o str> {
    if op.op < pgarbor_common::FIRST_NORMAL_OID {
        return Some(&op.name);
    }
    let Some(info) = env.operator_info(op.op) else { return Some(&op.name) };
    match info.restrict {
        0 => None,
        101 => Some("="),
        102 => Some("<>"),
        103 => Some("<"),
        104 => Some(">"),
        336 => Some("<="),
        337 => Some(">="),
        _ => Some(&op.name),
    }
}
