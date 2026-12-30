//! Table-level locks taken by DDL and maintenance statements, at PostgreSQL's lock levels. Held to
//! the end of the transaction; waiting honours lock_timeout, statement_timeout, cancel and the
//! deadlock detector (core lock manager).

use pgarbor_types::Datum;
use pgarbor_catalog::ddl::alter_column::ColumnAttribute;
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, PubMemberOp};
use pgarbor_catalog::ddl::spec::{ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::model::{Constraint, ConstraintKind, ObjClass, ObjectAddress, RelKind};
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::stmt::{AlterTableCmd, DetachMode};
use pgarbor_catalog::txn::CatalogTxn;
use pgarbor_catalog::DropBehavior;
use pgarbor_catalog::drop::DropPlan;

use crate::txn::ExecCatalogStore;

use crate::context::ExecContext;
use crate::error;

/// Lock one relation in `mode`, waiting for conflicting holders. An index is locked alone. OIDs that are not (or no longer) relations
/// are ignored: the catalog statement that follows reports them.
pub(crate) fn lock_relation(cx: &mut ExecContext, oid: Oid, mode: LockMode) -> Result<()> {
    let env = cx.se.env.clone();
    wait_for(cx, env.snapshot(), oid, mode)
}

/// The rows of `pg_get_publication_tables` (relation second), each table locked as PG's
/// `try_table_open` does: one that a concurrent DROP removed while this waited is left out.
pub(crate) fn lock_published(cx: &mut ExecContext, rows: Vec<Datum>) -> Result<Vec<Datum>> {
    let relation = |row: &Datum| match row {
        Datum::Record(fields) => fields.get(1).and_then(Datum::as_oid),
        _ => None,
    };
    for oid in rows.iter().filter_map(relation) {
        lock_relation(cx, oid, LockMode::AccessShare)?;
    }
    let latest = crate::utility::latest_catalog(cx)?;
    Ok(rows.into_iter().filter(|row| relation(row).is_some_and(|oid| latest.relation(oid).is_some())).collect())
}

fn wait_for(cx: &mut ExecContext, snap: &CatalogSnapshot, oid: Oid, mode: LockMode) -> Result<()> {
    cx.check_interrupts()?;
    if !cx.txn.lock_relation(oid, mode, WaitPolicy::Block)? {
        let name = snap.relation(oid).map_or_else(|| oid.to_string(), |r| r.name.clone());
        return Err(error::relation_lock_not_available(&name));
    }
    cx.txn.note_schema_lock(oid, mode);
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
            // DROP INDEX locks the table first, and the drop of a partition its parent, whose list of
            // partitions changes (PG `RangeVarCallbackForDropRelation`).
            let indexed = env.snapshot().index(oid).map(|i| i.table);
            let parent = env.snapshot().relation(oid).and_then(|r| r.partition_of.as_ref()).map(|(p, _)| *p);
            for first in indexed.into_iter().chain(parent) {
                lock_relation(cx, first, LockMode::AccessExclusive)?;
            }
            lock_relation(cx, oid, LockMode::AccessExclusive)?;
            if let Some(toast) = env.snapshot().relation(oid).and_then(|r| r.toast.as_ref()) {
                lock_relation(cx, toast.table, LockMode::AccessExclusive)?;
            }
            // The index goes from every partition too. The tables come before their indexes, as in every
            // other statement, or the two could wait for each other.
            if let Some(table) = indexed.filter(|_| env.snapshot().is_partitioned(oid)) {
                for member in env.snapshot().inheritance_tree(table).into_iter().skip(1) {
                    lock_relation(cx, member, LockMode::AccessExclusive)?;
                }
            }
        }
    }
    Ok(())
}

/// Lock the relations a DROP removed by dependency (CASCADE, partitions, owned sequences). The
/// removal is not committed yet, so waiting here still keeps readers of the old state safe.
pub(crate) fn lock_dropped(cx: &mut ExecContext, before: &CatalogSnapshot, dropped: &[ObjectAddress]) -> Result<()> {
    for address in dropped {
        // A foreign key that goes takes its triggers off both tables (PG `RemoveTriggerById`).
        if address.class == ObjClass::Constraint
            && let Some(c) = before.constraint(address.oid).filter(|c| c.parent == 0)
            && let Some(fk) = c.fk.as_ref()
        {
            wait_for(cx, before, fk.ref_table, LockMode::AccessExclusive)?;
            wait_for(cx, before, c.table, LockMode::AccessExclusive)?;
        }
        if address.class == ObjClass::Relation && address.sub_id == 0 {
            wait_for(cx, before, address.oid, LockMode::AccessExclusive)?;
            if let Some(toast) = before.relation(address.oid).and_then(|r| r.toast.as_ref()) {
                wait_for(cx, before, toast.table, LockMode::AccessExclusive)?;
            }
            // The default partition takes over the rows of a partition that goes (PG
            // `heap_drop_with_catalog`).
            let Some((parent, _)) = before.relation(address.oid).and_then(|r| r.partition_of.as_ref()) else { continue };
            wait_for(cx, before, *parent, LockMode::AccessExclusive)?;
            if let Some(default) = default_partition(before, *parent)? {
                wait_for(cx, before, default, LockMode::AccessExclusive)?;
            }
        }
    }
    lock_owners_of_dropped(cx, before, dropped)?;
    Ok(())
}

/// Lock the tables a drop will remove or change, its dependents too, before the catalog lock is taken:
/// whoever waits there for a table must not keep unrelated schema changes waiting. The plan is made
/// without writing; the drop itself plans again and reports whatever is wrong with the statement. A
/// catalog change committed during a wait starts the statement again.
pub(crate) fn lock_drop_plan(
    cx: &mut ExecContext,
    kind: DropKind,
    targets: &[DropTarget],
    if_exists: bool,
    behavior: DropBehavior,
) -> Result<()> {
    let env = cx.se.env.clone();
    let plan = {
        let mut store = ExecCatalogStore::new(&mut *cx.txn);
        CatalogTxn::begin(&mut store, &env).and_then(|mut ddl| ddl.plan_by_names(kind, targets, if_exists, behavior))
    };
    let Ok(plan) = plan else { return Ok(()) };
    lock_planned(cx, env.snapshot(), &plan)
}

/// [`lock_drop_plan`] for `DROP OWNED`, which also changes the policies that name the roles (PG
/// `RemoveRoleFromObjectPolicy` locks their tables as a drop does).
pub(crate) fn lock_drop_owned_plan(cx: &mut ExecContext, roles: &[Oid], behavior: DropBehavior) -> Result<()> {
    let env = cx.se.env.clone();
    let plan = {
        let mut store = ExecCatalogStore::new(&mut *cx.txn);
        CatalogTxn::begin(&mut store, &env).and_then(|mut ddl| ddl.plan_owned(roles, behavior))
    };
    let Ok((plan, policy_tables)) = plan else { return Ok(()) };
    lock_planned(cx, env.snapshot(), &plan)?;
    policy_tables.into_iter().try_for_each(|table| lock_relation(cx, table, LockMode::AccessExclusive))
}

fn lock_planned(cx: &mut ExecContext, snapshot: &CatalogSnapshot, plan: &DropPlan) -> Result<()> {
    let dropped: Vec<ObjectAddress> = plan.items.iter().map(|item| item.address).collect();
    // Tables before their indexes, as in every other statement.
    for address in &dropped {
        let table = match address.class {
            ObjClass::Relation if address.sub_id == 0 => {
                snapshot.index(address.oid).map(|i| i.table).or_else(|| snapshot.relation(address.oid).map(|r| r.oid))
            }
            ObjClass::Relation | ObjClass::Trigger | ObjClass::Policy | ObjClass::Rewrite => {
                owning_relation(snapshot, address)
            }
            _ => None,
        };
        if let Some(table) = table {
            lock_relation(cx, table, LockMode::AccessExclusive)?;
        }
    }
    lock_dropped(cx, snapshot, &dropped)
}

/// The relation that PostgreSQL locks to change the object: the relation itself (a column's too), or the
/// table of a constraint, trigger, policy or rule.
pub(crate) fn owning_relation(snapshot: &CatalogSnapshot, address: &ObjectAddress) -> Option<Oid> {
    match address.class {
        ObjClass::Relation => Some(address.oid),
        ObjClass::Constraint => snapshot.constraint(address.oid).map(|c| c.table).filter(|t| *t != 0),
        ObjClass::Trigger => snapshot.trigger(address.oid).map(|t| t.relation),
        ObjClass::Policy => {
            snapshot.user_relations().find(|r| r.policies.iter().any(|p| p.oid == address.oid)).map(|r| r.oid)
        }
        ObjClass::Rewrite => {
            let owner = snapshot.user_relations().find(|r| r.rules.iter().any(|x| x.oid == address.oid));
            // The `_RETURN` rule of a view is addressed by the view itself.
            owner.map(|r| r.oid).or_else(|| snapshot.relation(address.oid).map(|r| r.oid))
        }
        _ => None,
    }
}

/// ACCESS SHARE on the relations a stored query reads, as analysing it does in PostgreSQL. With
/// `through_views`, for a query that is going to run, also on what the views among them read.
pub(crate) fn lock_queried(cx: &mut ExecContext, depends_on: &[ObjectAddress], through_views: bool) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let mut pending: Vec<Oid> = depends_on.iter().filter(|a| a.class == ObjClass::Relation).map(|a| a.oid).collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(oid) = pending.pop() {
        let Some(relation) = snapshot.relation(oid) else { continue };
        if !seen.insert(oid) {
            continue;
        }
        lock_relation(cx, oid, LockMode::AccessShare)?;
        if let Some(view) = relation.view.as_ref().filter(|_| through_views && relation.kind == RelKind::View) {
            pending.extend(view.query.depends_on.iter().filter(|a| a.class == ObjClass::Relation).map(|a| a.oid));
        }
    }
    Ok(())
}

/// The default partition of `parent`.
pub(crate) fn default_partition(snap: &CatalogSnapshot, parent: Oid) -> Result<Option<Oid>> {
    let partitions = pgarbor_catalog::partition::partitions_of(snap, parent)?;
    Ok(partitions.into_iter().find(|(_, bound)| bound.is_default()).map(|(oid, _)| oid))
}

/// Lock the default partition of `parent` and all below it before the bounds of the others change,
/// because it takes the rows they leave.
fn lock_default_partition(cx: &mut ExecContext, parent: Oid) -> Result<()> {
    let env = cx.se.env.clone();
    let Some(default) = default_partition(env.snapshot(), parent)? else { return Ok(()) };
    for member in env.snapshot().inheritance_tree(default) {
        lock_relation(cx, member, LockMode::AccessExclusive)?;
    }
    Ok(())
}

/// `CREATE TABLE`: its inheritance parents (SHARE UPDATE EXCLUSIVE), or the table it is a partition of
/// with the default partition (ACCESS EXCLUSIVE), and the tables its foreign keys reference (SHARE ROW
/// EXCLUSIVE). OIDs that stand for the new table itself are not relations yet.
pub(crate) fn lock_create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<()> {
    if let Some(of) = &spec.extra.partition_of {
        lock_relation(cx, of.parent, LockMode::AccessExclusive)?;
        lock_default_partition(cx, of.parent)?;
        lock_cloned_key_tables(cx, of.parent)?;
    }
    for like in &spec.extra.like_clauses {
        lock_relation(cx, like.source, LockMode::AccessShare)?;
    }
    for &parent in &spec.inherits {
        lock_relation(cx, parent, LockMode::ShareUpdateExclusive)?;
    }
    for constraint in &spec.constraints {
        if let ConstraintSpecKind::ForeignKey { ref_table, .. } = &constraint.kind
            && cx.se.env.snapshot().relation(*ref_table).is_some() {
                lock_relation(cx, *ref_table, LockMode::ShareRowExclusive)?;
            }
    }
    Ok(())
}

/// ATTACH PARTITION clones onto the new partition the foreign keys declared on `table` or above it,
/// and those referencing it. PG locks the table at the other end of each, and its partitions, in
/// SHARE ROW EXCLUSIVE mode.
fn lock_cloned_key_tables(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let mut others = Vec::new();
    for owner in std::iter::once(table).chain(snapshot.partition_ancestors(table)) {
        for c in snapshot.constraints_of(owner) {
            if let Some(fk) = c.fk.as_ref().filter(|_| c.kind == ConstraintKind::ForeignKey) {
                others.extend(snapshot.inheritance_tree(fk.ref_table));
            }
        }
        for c in snapshot.foreign_keys_referencing(owner) {
            others.extend(snapshot.inheritance_tree(c.table));
        }
    }
    others.into_iter().try_for_each(|other| lock_relation(cx, other, LockMode::ShareRowExclusive))
}

/// The partition that leaves `parent` gets foreign keys of its own for those declared on `parent` or above
/// it. PG locks each table they reference, and its partitions, in SHARE ROW EXCLUSIVE mode.
pub(crate) fn lock_referenced_tables(cx: &mut ExecContext, parent: Oid) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let mut others = Vec::new();
    for owner in std::iter::once(parent).chain(snapshot.partition_ancestors(parent)) {
        for c in snapshot.constraints_of(owner) {
            if let Some(fk) = c.fk.as_ref().filter(|_| c.kind == ConstraintKind::ForeignKey) {
                others.extend(snapshot.inheritance_tree(fk.ref_table));
            }
        }
    }
    others.into_iter().try_for_each(|other| lock_relation(cx, other, LockMode::ShareRowExclusive))
}

/// The tables that a foreign key over column `name` of `table` ties to it.
fn keyed_through(snapshot: &CatalogSnapshot, table: Oid, name: &str) -> Vec<Oid> {
    let columns = snapshot.relation(table).map(|r| &r.columns);
    let Some(attnum) = columns.and_then(|c| c.iter().find(|c| !c.dropped && c.name == name)).map(|c| c.attnum) else {
        return Vec::new();
    };
    let own = snapshot.constraints_of(table).into_iter().filter(|c| c.columns.contains(&attnum));
    let own = own.filter_map(|c| c.fk.as_ref().map(|f| f.ref_table));
    let incoming = snapshot.foreign_keys_referencing(table).into_iter();
    let incoming = incoming.filter(|c| c.fk.as_ref().is_some_and(|f| f.ref_columns.contains(&attnum))).map(|c| c.table);
    own.chain(incoming).filter(|other| *other != table).collect()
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
        | AlterTableCmd::DetachPartition { mode: DetachMode::Concurrently | DetachMode::Finalize, .. }
        | AlterTableCmd::AttachIndexPartition { .. } => LockMode::ShareUpdateExclusive,
        // Bound for another table: the constraint that a concurrent detach leaves on the partition.
        AlterTableCmd::OnTypedTable { cmd, .. } if matches!(**cmd, AlterTableCmd::AddConstraint(_)) => {
            LockMode::ShareUpdateExclusive
        }
        AlterTableCmd::EnableTrigger { .. } => LockMode::ShareRowExclusive,
        AlterTableCmd::SetRuleEnabled { .. } => LockMode::AccessExclusive,
        AlterTableCmd::ForeignOptions { .. } => LockMode::AccessExclusive,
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
        AlterTableCmd::SetRuleEnabled { .. } => partitioned,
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
        | AlterTableCmd::OfType(_)
        | AlterTableCmd::AttachPartition { .. }
        | AlterTableCmd::AttachIndexPartition { .. }
        | AlterTableCmd::DetachPartition { .. }
        | AlterTableCmd::OnTypedTable { .. }
        | AlterTableCmd::RowSecurity { .. }
        | AlterTableCmd::ClusterOn { .. }
        | AlterTableCmd::ForeignOptions { .. } => false,
    }
}

/// The tables with a foreign key to partitioned table `parent` or one above it.
fn referencing_tables(snap: &CatalogSnapshot, parent: Oid) -> Vec<Oid> {
    let line = std::iter::once(parent).chain(snap.partition_ancestors(parent));
    let keys = line.flat_map(|referenced| snap.foreign_keys_referencing(referenced));
    keys.filter(|k| k.kind == ConstraintKind::ForeignKey && k.parent == 0).map(|k| k.table).collect()
}

/// DETACH PARTITION: writers of the partition may go on while CONCURRENTLY marks it. Tables with a
/// foreign key to the partitioned table keep their rows until the check that none refers to the partition
/// is committed (PG `ATDetachCheckNoForeignKeyRefs`).
fn lock_detach(cx: &mut ExecContext, parent: Oid, partition: Oid, mode: DetachMode) -> Result<()> {
    if mode == DetachMode::Plain {
        // Its rows still fit when it takes more, so what is below it is not read.
        if let Some(default) = default_partition(cx.se.env.clone().snapshot(), parent)? {
            lock_relation(cx, default, LockMode::AccessExclusive)?;
        }
    }
    if mode == DetachMode::Plain {
        lock_referenced_tables(cx, parent)?;
    }
    let own = if mode == DetachMode::Concurrently { LockMode::ShareUpdateExclusive } else { LockMode::AccessExclusive };
    lock_relation(cx, partition, own)?;
    if mode != DetachMode::Finalize {
        for table in referencing_tables(cx.se.env.clone().snapshot(), parent) {
            lock_relation(cx, table, LockMode::Share)?;
        }
    }
    if mode == DetachMode::Concurrently { Ok(()) } else { lock_removed_references(cx, parent) }
}

/// A partition that leaves `parent` for good takes a part of each foreign key to it with it: a change of the
/// tables that have the key (PG `RemoveConstraintById`).
pub(crate) fn lock_removed_references(cx: &mut ExecContext, parent: Oid) -> Result<()> {
    for table in referencing_tables(cx.se.env.clone().snapshot(), parent) {
        lock_relation(cx, table, LockMode::AccessExclusive)?;
    }
    Ok(())
}

/// `ALTER TABLE`: the strongest level of its commands, on the table and, when one of them recurses
/// (and not `ONLY`), on every inheritance descendant.
pub(crate) fn lock_alter_table(cx: &mut ExecContext, table: Oid, commands: &[AlterTableCmd], only: bool) -> Result<()> {
    // A view's options change what its query means (PG `AlterTableGetRelOptionsLockLevel`).
    let view = cx.se.env.snapshot().relation(table).is_some_and(|r| r.kind == RelKind::View);
    let mode_of = |cmd: &AlterTableCmd| match cmd {
        AlterTableCmd::SetOptions { .. } if view => LockMode::AccessExclusive,
        _ => command_mode(cmd),
    };
    let Some(mode) = commands.iter().map(mode_of).max_by_key(|m| level(*m)) else { return Ok(()) };
    lock_relation(cx, table, mode)?;
    // Adding a foreign key also locks the referenced table against writers.
    for cmd in commands {
        // PG `ATExecSetRelOptions`: also lock the table's TOAST table in the same mode.
        if matches!(cmd, AlterTableCmd::SetOptions { .. }) {
            let env = cx.se.env.clone();
            if let Some(toast) = env.snapshot().relation(table).and_then(|r| r.toast.as_ref()) {
                lock_relation(cx, toast.table, mode)?;
            }
        }
        // PG `ATExecClusterOn`: lock the chosen index in the same mode.
        if let AlterTableCmd::ClusterOn { index: Some(index_oid) } = cmd {
            lock_relation(cx, *index_oid, mode)?;
        }
        if let AlterTableCmd::AttachPartition { child, .. } = cmd {
            lock_default_partition(cx, table)?;
            for member in cx.se.env.clone().snapshot().inheritance_tree(*child) {
                lock_relation(cx, member, LockMode::AccessExclusive)?;
            }
            lock_cloned_key_tables(cx, table)?;
        }
        if let AlterTableCmd::DetachPartition { partition, mode } = cmd {
            lock_detach(cx, table, *partition, *mode)?;
        }
        // Dropping a foreign key removes its triggers from the referenced table (PG `ATExecDropConstraint`).
        if let AlterTableCmd::DropConstraint { name, .. } = cmd {
            let env = cx.se.env.clone();
            let referenced = env.snapshot().constraints_of(table).into_iter().find(|c| c.name == *name);
            if let Some(fk) = referenced.and_then(|c| c.fk.as_ref()) {
                lock_relation(cx, fk.ref_table, LockMode::AccessExclusive)?;
            }
        }
        // A column that goes or changes its type takes the foreign keys on it along, to be removed or made
        // again: the table at the other end of each is locked (PG `ATExecAlterColumnType`, `RemoveTriggerById`).
        if let AlterTableCmd::DropColumn { name, .. } | AlterTableCmd::AlterColumnType { column: name, .. } = cmd {
            for other in keyed_through(cx.se.env.clone().snapshot(), table, name) {
                lock_relation(cx, other, LockMode::AccessExclusive)?;
            }
        }
        let AlterTableCmd::AddConstraint(spec) = cmd else { continue };
        if let ConstraintSpecKind::ForeignKey { ref_table, .. } = &spec.kind {
            lock_relation(cx, *ref_table, LockMode::ShareRowExclusive)?;
            // PG `transformFkeyGetPrimaryKey` / `RI_Initial_Check`: lock indexes in AccessShare.
            let env = cx.se.env.clone();
            let snap = env.snapshot();
            for idx in snap.indexes_of(*ref_table) {
                if !spec.not_valid || idx.unique {
                    lock_relation(cx, idx.oid, LockMode::AccessShare)?;
                }
            }
            if !spec.not_valid {
                for idx in snap.indexes_of(table) {
                    lock_relation(cx, idx.oid, LockMode::AccessShare)?;
                }
            }
        }
    }
    lock_validated_keys(cx, table, commands)?;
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

/// The descendants of `table`, each in `mode`, after the table itself (PG `find_all_inheritors`).
pub(crate) fn lock_descendants(cx: &mut ExecContext, table: Oid, mode: LockMode) -> Result<()> {
    let env = cx.se.env.clone();
    env.snapshot().inheritance_tree(table).into_iter().skip(1).try_for_each(|member| lock_relation(cx, member, mode))
}

/// A column, default, trigger, policy, rule or constraint that goes by dependency changes what a write of its
/// table must obey: ACCESS EXCLUSIVE on the table (PG `RemoveAttributeById`, `RemoveAttrDefaultById`,
/// `RemoveTriggerById`, ...). Foreign keys are locked with the tables at both ends.
fn lock_owners_of_dropped(cx: &mut ExecContext, before: &CatalogSnapshot, dropped: &[ObjectAddress]) -> Result<()> {
    for address in dropped {
        let owner = match address.class {
            ObjClass::Relation if address.sub_id != 0 => Some(address.oid),
            ObjClass::Trigger => before.trigger(address.oid).map(|t| t.relation),
            ObjClass::AttrDefault => before.indexes().attrdef_owner.get(&address.oid).map(|(table, _)| *table),
            ObjClass::Constraint => {
                let found = before.constraint(address.oid).filter(|c| c.kind != ConstraintKind::ForeignKey);
                found.map(|c| c.table).filter(|table| *table != 0)
            }
            ObjClass::Policy => {
                let mut tables = before.data().relations.values();
                tables.find(|r| r.policies.iter().any(|p| p.oid == address.oid)).map(|r| r.oid)
            }
            _ => None,
        };
        if let Some(owner) = owner {
            wait_for(cx, before, owner, LockMode::AccessExclusive)?;
        }
    }
    Ok(())
}

/// VALIDATE CONSTRAINT of a foreign key reads the referenced table with `FOR KEY SHARE`.
fn lock_validated_keys(cx: &mut ExecContext, table: Oid, commands: &[AlterTableCmd]) -> Result<()> {
    for cmd in commands {
        let AlterTableCmd::ValidateConstraint { name } = cmd else { continue };
        let env = cx.se.env.clone();
        let found = env.snapshot().constraints_of(table).into_iter().find(|c| c.name == *name && !c.validated);
        if let Some(fk) = found.and_then(|c| c.fk.as_ref()) {
            lock_relation(cx, fk.ref_table, LockMode::RowShare)?;
            // PG `RI_Initial_Check`: validation reads indexes of both tables in AccessShare.
            let snap = env.snapshot();
            for idx in snap.indexes_of(fk.ref_table) {
                lock_relation(cx, idx.oid, LockMode::AccessShare)?;
            }
            for idx in snap.indexes_of(table) {
                lock_relation(cx, idx.oid, LockMode::AccessShare)?;
            }
        }
    }
    Ok(())
}

/// The table locks of the statements on publications and statistics objects (PG `OpenTableList`,
/// `CreateStatistics`, `RemoveStatisticsById`).
pub(crate) fn lock_ext_tables(cx: &mut ExecContext, stmt: &ExtDdl) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let mut tables: Vec<Oid> = Vec::new();
    match stmt {
        ExtDdl::CreatePublication { tables: named, .. } => tables.extend(named.iter().map(|t| t.relid)),
        ExtDdl::AlterPublicationMembers { name, op, tables: named, .. } => {
            tables.extend(named.iter().map(|t| t.relid));
            if *op == PubMemberOp::Set {
                let publication = snapshot.publications().into_iter().find(|p| p.name == *name).map(|p| p.oid);
                let members = snapshot.publication_rels().into_iter().filter(|r| Some(r.publication) == publication);
                tables.extend(members.map(|r| r.relid));
            }
        }
        ExtDdl::CreateStatistics(spec) => tables.push(spec.relation),
        ExtDdl::DropStatistics { names, .. } => {
            for name in names {
                // A name that is not found is reported by the statement itself.
                let found = env.lookup_statistic(name).ok().flatten().and_then(|oid| snapshot.statistic_ext(oid));
                tables.extend(found.map(|s| s.relation));
            }
        }
        _ => {}
    }
    tables.into_iter().try_for_each(|table| lock_relation(cx, table, LockMode::ShareUpdateExclusive))
}
