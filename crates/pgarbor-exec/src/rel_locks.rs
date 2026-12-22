//! Table-level locks taken by DDL and maintenance statements, at PostgreSQL's lock levels. Held to
//! the end of the transaction; waiting honours lock_timeout, statement_timeout, cancel and the
//! deadlock detector (core lock manager).

use pgarbor_catalog::ddl::alter_column::ColumnAttribute;
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::spec::{ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::stmt::AlterTableCmd;

use crate::context::ExecContext;
use crate::error;

/// Lock one relation in `mode`, waiting for conflicting holders. An index also locks its table,
/// table first (PG `RangeVarCallbackForDropRelation`). OIDs that are not (or no longer) relations
/// are ignored: the catalog statement that follows reports them.
pub(crate) fn lock_relation(cx: &mut ExecContext, oid: Oid, mode: LockMode) -> Result<()> {
    let env = cx.se.env.clone();
    let snap = env.snapshot();
    if let Some(table) = snap.index(oid).map(|i| i.table) {
        wait_for(cx, snap, table, mode)?;
    }
    wait_for(cx, snap, oid, mode)
}

fn wait_for(cx: &mut ExecContext, snap: &CatalogSnapshot, oid: Oid, mode: LockMode) -> Result<()> {
    cx.check_interrupts()?;
    if !cx.txn.lock_relation(oid, mode, WaitPolicy::Block)? {
        let name = snap.relation(oid).map_or_else(|| oid.to_string(), |r| r.name.clone());
        return Err(error::relation_lock_not_available(&name));
    }
    Ok(())
}

/// `DROP TABLE | VIEW | ... name, ...`: ACCESS EXCLUSIVE on every named relation that exists,
/// before the catalog is touched. Dependents removed with them are locked by
/// [`lock_dropped`].
pub(crate) fn lock_drop_targets(cx: &mut ExecContext, kind: DropKind, targets: &[DropTarget]) -> Result<()> {
    use DropKind::{ForeignTable, Index, MaterializedView, Sequence, Table, View};
    if !matches!(kind, Table | View | MaterializedView | Index | Sequence | ForeignTable) {
        return Ok(());
    }
    let env = cx.se.env.clone();
    for target in targets {
        let oid = match env.lookup_class(target.schema.as_deref(), &target.name)? {
            Some(ClassRef::Relation(oid) | ClassRef::Index(oid) | ClassRef::Sequence(oid)) => oid,
            Some(ClassRef::SystemIndex(_)) | None => continue,
        };
        lock_relation(cx, oid, LockMode::AccessExclusive)?;
    }
    Ok(())
}

/// Lock the relations a DROP removed by dependency (CASCADE, partitions, owned sequences). The
/// removal is not committed yet, so waiting here still keeps readers of the old state safe.
pub(crate) fn lock_dropped(cx: &mut ExecContext, before: &CatalogSnapshot, dropped: &[ObjectAddress]) -> Result<()> {
    for address in dropped {
        if address.class == ObjClass::Relation && address.sub_id == 0 {
            wait_for(cx, before, address.oid, LockMode::AccessExclusive)?;
        }
    }
    Ok(())
}

/// `CREATE TABLE`: its inheritance parents (SHARE UPDATE EXCLUSIVE) and the tables its foreign keys
/// reference (SHARE ROW EXCLUSIVE). OIDs that stand for the new table itself are not relations yet.
pub(crate) fn lock_create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<()> {
    for &parent in &spec.inherits {
        lock_relation(cx, parent, LockMode::ShareUpdateExclusive)?;
    }
    for constraint in &spec.constraints {
        if let ConstraintSpecKind::ForeignKey { ref_table, .. } = &constraint.kind {
            if cx.se.env.snapshot().relation(*ref_table).is_some() {
                lock_relation(cx, *ref_table, LockMode::ShareRowExclusive)?;
            }
        }
    }
    Ok(())
}

/// PG `AlterTableGetLockLevel` for one command.
fn command_mode(cmd: &AlterTableCmd) -> LockMode {
    match cmd {
        AlterTableCmd::SetColumnAttribute {
            attr: ColumnAttribute::Statistics(_) | ColumnAttribute::Options(_) | ColumnAttribute::ResetOptions(_),
            ..
        }
        | AlterTableCmd::SetOptions { .. }
        | AlterTableCmd::ValidateConstraint { .. }
        | AlterTableCmd::ClusterOn { .. }
        | AlterTableCmd::AttachPartition { .. } => LockMode::ShareUpdateExclusive,
        AlterTableCmd::AddConstraint(spec) if matches!(spec.kind, ConstraintSpecKind::ForeignKey { .. }) => {
            LockMode::ShareRowExclusive
        }
        _ => LockMode::AccessExclusive,
    }
}

/// Position of a table mode in PG's numbering (the strongest command decides the statement's lock).
fn level(mode: LockMode) -> u8 {
    match mode {
        LockMode::ShareUpdateExclusive => 1,
        LockMode::ShareRowExclusive => 2,
        _ => 3,
    }
}

/// `ALTER TABLE`: the strongest level of its commands, on the table and (unless `ONLY`) every
/// inheritance descendant.
pub(crate) fn lock_alter_table(cx: &mut ExecContext, table: Oid, commands: &[AlterTableCmd], only: bool) -> Result<()> {
    let Some(mode) = commands.iter().map(command_mode).max_by_key(|m| level(*m)) else { return Ok(()) };
    lock_relation(cx, table, mode)?;
    // Adding a foreign key also locks the referenced table against writers.
    for cmd in commands {
        if let AlterTableCmd::AttachPartition { child, .. } = cmd {
            lock_relation(cx, *child, LockMode::AccessExclusive)?;
        }
        let AlterTableCmd::AddConstraint(spec) = cmd else { continue };
        if let ConstraintSpecKind::ForeignKey { ref_table, .. } = &spec.kind {
            lock_relation(cx, *ref_table, LockMode::ShareRowExclusive)?;
        }
    }
    if only {
        return Ok(());
    }
    let env = cx.se.env.clone();
    let mut pending = env.snapshot().inheritance_children(table);
    while let Some(child) = pending.pop() {
        lock_relation(cx, child, mode)?;
        pending.extend(env.snapshot().inheritance_children(child));
    }
    Ok(())
}
