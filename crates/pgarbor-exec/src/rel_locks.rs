//! Table-level locks taken by DDL and maintenance statements, at PostgreSQL's lock levels. Held to
//! the end of the transaction; waiting honours lock_timeout, statement_timeout, cancel and the
//! deadlock detector (core lock manager).

use pgarbor_catalog::ddl::alter_column::ColumnAttribute;
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::spec::{ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::model::{Constraint, ConstraintKind, ObjClass, ObjectAddress, RelKind};
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::stmt::AlterTableCmd;

use crate::context::ExecContext;
use crate::error;

/// Lock one relation in `mode`, waiting for conflicting holders. An index is locked alone. OIDs that are not (or no longer) relations
/// are ignored: the catalog statement that follows reports them.
pub(crate) fn lock_relation(cx: &mut ExecContext, oid: Oid, mode: LockMode) -> Result<()> {
    let env = cx.se.env.clone();
    wait_for(cx, env.snapshot(), oid, mode)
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
        let Some(class) = env.lookup_class(target.schema.as_deref(), &target.name)? else { continue };
        let oid = pgarbor_catalog::ddl::drop_stmt::check_drop_relation_kind(env.snapshot(), kind, class, &target.name)?;
        if !matches!(class, ClassRef::SystemIndex(_)) {
            // DROP INDEX locks the table first (PG `RangeVarCallbackForDropRelation`).
            if let Some(table) = env.snapshot().index(oid).map(|i| i.table) {
                lock_relation(cx, table, LockMode::AccessExclusive)?;
            }
            lock_relation(cx, oid, LockMode::AccessExclusive)?;
        }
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
        | AlterTableCmd::AttachPartition { .. }
        | AlterTableCmd::AttachIndexPartition { .. } => LockMode::ShareUpdateExclusive,
        AlterTableCmd::EnableTrigger { .. } => LockMode::ShareRowExclusive,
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

/// Whether PG `ATPrepCmd` takes `cmd` down to the descendants of `table`, locking them.
fn recurses(snapshot: &CatalogSnapshot, table: Oid, cmd: &AlterTableCmd) -> bool {
    let partitioned = snapshot.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable);
    let constraint = |name: &str| snapshot.constraints_of(table).into_iter().find(|c| c.name == name);
    // Only CHECK and NOT NULL constraints are inherited by plain inheritance children.
    let inherited =
        |c: &Constraint| matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull) && !c.no_inherit;
    match cmd {
        AlterTableCmd::AddColumn { .. }
        | AlterTableCmd::DropColumn { .. }
        | AlterTableCmd::RenameColumn { .. }
        | AlterTableCmd::AlterColumnType { .. }
        | AlterTableCmd::SetDefault { .. }
        | AlterTableCmd::SetNotNull { .. }
        | AlterTableCmd::DropNotNull { .. }
        | AlterTableCmd::SetExpression { .. }
        | AlterTableCmd::DropExpression { .. }
        | AlterTableCmd::AddConstraint(_) => true,
        AlterTableCmd::SetColumnAttribute { attr, .. } => {
            matches!(attr, ColumnAttribute::Statistics(_) | ColumnAttribute::Storage(_))
        }
        // Identity belongs to partitions, not to inheritance children; RESTART only moves the
        // parent's sequence.
        AlterTableCmd::AddIdentity { .. } | AlterTableCmd::DropIdentity { .. } => partitioned,
        AlterTableCmd::SetIdentity { kind, .. } => partitioned && kind.is_some(),
        AlterTableCmd::EnableTrigger { .. } => partitioned,
        AlterTableCmd::DropConstraint { name, .. } => constraint(name).is_some_and(|c| partitioned || inherited(c)),
        AlterTableCmd::RenameConstraint { old, .. } => constraint(old).is_some_and(inherited),
        AlterTableCmd::ValidateConstraint { name } => constraint(name).is_some_and(|c| !c.validated && inherited(c)),
        AlterTableCmd::AlterConstraint { name, .. } => constraint(name)
            .is_some_and(|c| partitioned || matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull)),
        AlterTableCmd::SetOptions { .. }
        | AlterTableCmd::SetLogged(_)
        | AlterTableCmd::SetAccessMethod(_)
        | AlterTableCmd::SetTablespace(_)
        | AlterTableCmd::ReplicaIdentity(_)
        | AlterTableCmd::Inherit { .. }
        | AlterTableCmd::AttachPartition { .. }
        | AlterTableCmd::AttachIndexPartition { .. }
        | AlterTableCmd::DetachPartition { .. }
        | AlterTableCmd::OnTypedTable { .. }
        | AlterTableCmd::RowSecurity { .. }
        | AlterTableCmd::ClusterOn { .. } => false,
    }
}

/// `ALTER TABLE`: the strongest level of its commands, on the table and, when one of them recurses
/// (and not `ONLY`), on every inheritance descendant.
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
    let env = cx.se.env.clone();
    if only || !commands.iter().any(|cmd| recurses(env.snapshot(), table, cmd)) {
        return Ok(());
    }
    // PG `find_all_inheritors`: a descendant reached by several inheritance paths is locked once.
    for child in env.snapshot().inheritance_tree(table).into_iter().skip(1) {
        lock_relation(cx, child, mode)?;
    }
    Ok(())
}
