//! Partition ATTACH/DETACH and inheritance / OF TYPE ALTER TABLE binders for `ddl_alter`.

use pgarbor_catalog::errors;
use pgarbor_catalog::model::{ConstraintKind, RelKind, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{DataType, ObjectName, Statement};

use super::super::context::{Binder, ExprCtx};
use super::perm::kind_plural;
use super::{alter_target, bind_alter_table, lookup_target, qualify};
use crate::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement};

/// ALTER TABLE ... ATTACH PARTITION.
pub fn bind_attach_partition(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    partition: &ObjectName,
    for_values: &sqlparser::ast::ForValues,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let Some((oid, kind)) = alter_target(b, &qn)? else {
        if if_exists {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            });
        }
        return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
    };
    // `lookup_target` reports every index as `Index`; the catalog knows the partitioned ones.
    let kind = match kind {
        RelKind::Index => b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k),
        other => other,
    };
    if kind == RelKind::PartitionedIndex {
        // ALTER TABLE accepts the index, but a partition of one has no bound (PG `transformPartitionCmd`).
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("\"{}\" is not a partitioned table", qn.name)));
    }
    if kind != RelKind::PartitionedTable {
        return Err(errors::alter_action_not_supported("ATTACH PARTITION", &qn.name, kind_plural(kind)));
    }
    let child = qualify(b, partition)?;
    let Some((child_oid, child_kind)) = lookup_target(b, &child)? else {
        return Err(b.env.missing_relation(child.schema_str(), &child.name));
    };
    match child_kind {
        RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable => {}
        RelKind::Index | RelKind::PartitionedIndex | RelKind::CompositeType => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", child.name))
                .with_detail(format!("This operation is not supported for {}.", kind_plural(child_kind))));
        }
        other => return Err(errors::alter_action_not_supported("ATTACH PARTITION", &child.name, kind_plural(other))),
    }
    let parent = b
        .env
        .snapshot()
        .relation(oid)
        .cloned()
        .ok_or_else(|| PgError::internal("partitioned table vanished"))?;
    let after = super::super::ddl_partition::after_parent_name(b, partition);
    let of = super::super::ddl_partition::bind_partition_bound(b, &parent, for_values, after)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![AlterTableCmd::AttachPartition { child: child_oid, of: Box::new(of) }],
        only: false,
    })))
}

/// ALTER INDEX ... ATTACH PARTITION.
pub fn bind_attach_index_partition(b: &mut Binder, name: &ObjectName, partition: &ObjectName) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let Some((oid, kind)) = alter_target(b, &qn)? else {
        return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
    };
    // `lookup_target` reports every index as `Index`; the catalog knows the partitioned ones.
    let kind = match kind {
        RelKind::Index => b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k),
        other => other,
    };
    match kind {
        RelKind::PartitionedIndex => {}
        RelKind::Index => return Err(errors::alter_action_not_supported("ATTACH PARTITION", &qn.name, kind_plural(kind))),
        _ => return Err(errors::not_a(&qn.name, "index")),
    }
    let child = qualify(b, partition)?;
    let index = match lookup_target(b, &child)? {
        Some((index, RelKind::Index | RelKind::PartitionedIndex)) => index,
        Some(_) => {
            return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("\"{}\" is not an index", child.name)))
        }
        None => return Err(b.env.missing_relation(child.schema_str(), &child.name)),
    };
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Index,
        commands: vec![AlterTableCmd::AttachIndexPartition { index }],
        only: false,
    })))
}


/// `ExtraStatement::AlterTableInherit`: `ALTER TABLE [IF EXISTS] t [NO] INHERIT parent`. The catalog
/// makes every compatibility check.
pub fn bind_alter_table_inherit(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    parent: &ObjectName,
    inherit: bool,
) -> Result<BoundStatement> {
    single_command(b, if_exists, name, |b| Ok(AlterTableCmd::Inherit { parent: inherit_parent(b, parent)?, inherit }))
}

/// `ExtraStatement::AlterTableOf`: `ALTER TABLE [IF EXISTS] t OF type` / `NOT OF`. The catalog makes every check
/// after the lookup of the type.
pub fn bind_alter_table_of(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    of_type: Option<&ObjectName>,
) -> Result<BoundStatement> {
    single_command(b, if_exists, name, |b| {
        let named = |t: &ObjectName| super::super::types::resolve_data_type(b, &DataType::Custom(t.clone(), Vec::new()), None);
        Ok(AlterTableCmd::OfType(of_type.map(named).transpose()?.map(|t| t.id.oid)))
    })
}

/// `ALTER TABLE [IF EXISTS] name <command>`.
fn single_command(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    command: impl FnOnce(&mut Binder) -> Result<AlterTableCmd>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let relation = match alter_target(b, &qn)? {
        Some((oid, _)) => oid,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let commands = vec![command(b)?];
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable { relation, keyword: AlterRelKeyword::Table, commands, only: false })))
}

pub(super) fn inherit_parent(b: &mut Binder, parent: &ObjectName) -> Result<Oid> {
    let pn = qualify(b, parent)?;
    match lookup_target(b, &pn)? {
        Some((p, _)) => Ok(p),
        None => Err(b.env.missing_relation(pn.schema_str(), &pn.name)),
    }
}

/// The CHECK that a concurrent detach leaves on the former partition, repeating its partition
/// constraint (PG `DetachAddConstraintIfNeeded`).
fn detached_bound_check(b: &mut Binder, parent: Oid, child: Oid) -> Result<Vec<AlterTableCmd>> {
    let snap = b.env.snapshot();
    if snap.relation(parent).and_then(|r| r.partition_key.as_ref()).is_some_and(|k| k.strategy == b'h') {
        // PG adds none: it would name the partitioned table by its OID.
        return Ok(Vec::new());
    }
    let Some((namespace, name, _)) = snap.class_identity(child) else { return Ok(Vec::new()) };
    let Some(schema) = snap.namespace(namespace).map(|n| n.name.clone()) else { return Ok(Vec::new()) };
    let quoted = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let table = format!("{}.{}", quoted(&schema), quoted(name));
    let Some(def) = pgarbor_catalog::partition::detached_constraint_def(b.env, child)? else { return Ok(Vec::new()) };
    let parsed = crate::parser::parse(&format!("ALTER TABLE {table} ADD CHECK ({def})"))?;
    let Some(crate::parser::Parsed::Ast(statement)) = parsed.into_iter().next().map(|r| r.parsed) else {
        return Err(PgError::internal("partition constraint did not parse"));
    };
    let Statement::AlterTable(at) = *statement else {
        return Err(PgError::internal("partition constraint did not parse"));
    };
    let BoundStatement::AlterTable(bound) = bind_alter_table(b, &at)? else {
        return Err(PgError::internal("partition constraint did not bind"));
    };
    let mut commands = Vec::with_capacity(bound.commands.len());
    for cmd in bound.commands {
        if let AlterTableCmd::AddConstraint(spec) = &cmd
            && let pgarbor_catalog::ddl::spec::ConstraintSpecKind::Check { expr, .. } = &spec.kind
                && implied_by_constraints(b, child, expr)? {
                    continue;
                }
        commands.push(AlterTableCmd::OnTypedTable { table: child, cmd: Box::new(cmd) });
    }
    Ok(commands)
}

/// Whether the validated CHECK and NOT NULL constraints of `table` already say what `check` says (PG
/// `PartConstraintImpliedByRelConstraint`).
fn implied_by_constraints(b: &mut Binder, table: Oid, check: &StoredExpr) -> Result<bool> {
    let env = b.env;
    let snap = env.snapshot();
    let constraints = snap.constraints_of(table);
    let checks = constraints.iter().filter(|c| c.validated && c.enforced).filter_map(|c| c.check.clone());
    let mut known: Vec<StoredExpr> = checks.collect();
    if let Some(rel) = snap.relation(table) {
        let unproven = |attnum: i16| {
            constraints.iter().any(|c| c.kind == ConstraintKind::NotNull && !c.validated && c.columns.contains(&attnum))
        };
        for column in rel.columns.iter().filter(|c| c.not_null && !c.dropped && !unproven(c.attnum)) {
            known.push(StoredExpr::new(format!("{} IS NOT NULL", pgarbor_types::text::format::quote_identifier(&column.name)?)));
        }
    }
    let mut quals = Vec::with_capacity(known.len());
    for stored in &known {
        quals.push(super::super::stored::bind_stored_expr(b, stored, table, ExprCtx::check())?);
    }
    let needed = super::super::stored::bind_stored_expr(b, check, table, ExprCtx::check())?;
    Ok(crate::predicate::weakly_implied_by(&quals, &needed))
}

/// `ExtraStatement::DetachPartition`.
pub fn bind_detach_partition(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    partition: &ObjectName,
    mode: crate::ir::DetachMode,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, _)) => oid,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    if let Some((_, name, kind)) = b.env.snapshot().class_identity(oid)
        && kind != RelKind::PartitionedTable {
            let action = match mode {
                crate::ir::DetachMode::Finalize => "DETACH PARTITION ... FINALIZE",
                _ => "DETACH PARTITION",
            };
            return Err(errors::alter_action_not_supported(action, name, kind_plural(kind)));
        }
    let pn = qualify(b, partition)?;
    let child = match lookup_target(b, &pn)? {
        Some((p, _)) => p,
        None => return Err(b.env.missing_relation(pn.schema_str(), &pn.name)),
    };
    let mut commands = vec![AlterTableCmd::DetachPartition { partition: child, mode }];
    let is_partition = b.env.snapshot().relation(child).and_then(|r| r.partition_of.as_ref()).is_some_and(|(p, _)| *p == oid);
    if mode == crate::ir::DetachMode::Concurrently && is_partition {
        commands.extend(detached_bound_check(b, oid, child)?);
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands,
        only: false,
    })))
}
