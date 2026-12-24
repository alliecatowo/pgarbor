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
    /// For a table scanned as a child of this one, whose privileges count in its place (PG `examine_variable`).
    pub root: Option<Oid>,
}

/// Whether every scan of `table` may read `attnum` of all its rows; an expression (negative number) needs
/// `SELECT` on the whole table. A table no scan was noted for is read as the current user.
pub(super) fn readable(env: &CatalogEnv, readers: &[StatReader], table: Oid, attnum: i16) -> bool {
    let current = StatReader { table, check_as: None, secured: false, root: None };
    let mut noted = readers.iter().filter(|r| r.table == table).peekable();
    if noted.peek().is_none() {
        return may_read(env, &current, attnum);
    }
    noted.all(|r| may_read(env, r, attnum))
}

/// An error in a stored ACL counts as no permission: the statistics then stay unused.
fn may_read(env: &CatalogEnv, reader: &StatReader, attnum: i16) -> bool {
    let snap = env.snapshot();
    let Some(mut rel) = snap.relation(reader.table) else { return false };
    let mut attnum = attnum;
    if let Some(root) = reader.root.and_then(|oid| snap.relation(oid)) {
        // A column goes by its name; an expression keeps its number, which asks for the whole table.
        if attnum > 0 {
            let child = usize::try_from(attnum - 1).ok().and_then(|i| rel.columns.get(i));
            let found = child.and_then(|c| root.columns.iter().find(|r| !r.dropped && r.name == c.name));
            let Some(found) = found else { return false };
            attnum = found.attnum;
        }
        rel = root;
    }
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

/// How conditions of an operator are estimated, by its `RESTRICT` function.
pub(super) enum Estimator<'o> {
    /// Like the built-in comparison of this name. An operator with an estimator not known here keeps its own.
    Comparison(&'o str),
    /// The same share whatever the column holds: `areasel` and the like, or no estimator at all.
    Fixed(f64),
}

pub(super) fn estimator<'o>(env: &CatalogEnv, op: &'o OpRef) -> Estimator<'o> {
    let own = Estimator::Comparison(op.name.as_str());
    if op.op < pgarbor_common::FIRST_NORMAL_OID {
        return own;
    }
    let Some(info) = env.operator_info(op.op) else { return own };
    match info.restrict {
        // PG `restriction_selectivity`: an operator without an estimator selects half of the rows.
        0 => Estimator::Fixed(0.5),
        101 => Estimator::Comparison("="),
        102 => Estimator::Comparison("<>"),
        103 => Estimator::Comparison("<"),
        104 => Estimator::Comparison(">"),
        336 => Estimator::Comparison("<="),
        337 => Estimator::Comparison(">="),
        139 => Estimator::Fixed(0.005),
        1300 | 1302 => Estimator::Fixed(0.001),
        _ => own,
    }
}

/// Whether the histogram of a column is in the order of `op`: a user's operator has to be in a btree operator family
/// (PG `comparison_ops_are_compatible`).
pub(super) fn follows_histogram(env: &CatalogEnv, op: Oid) -> bool {
    let btree = pgarbor_catalog::model::IndexMethod::Btree.am_oid();
    op < pgarbor_common::FIRST_NORMAL_OID
        || env.snapshot().user_opfamilies().filter(|f| f.method == btree).any(|f| f.operators.iter().any(|o| o.operator == op))
}
