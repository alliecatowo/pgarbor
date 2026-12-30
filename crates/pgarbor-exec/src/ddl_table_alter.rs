//! ALTER TABLE command dispatch, inheritance checks, column-type rewrites, and partition prevalidation.

use std::borrow::Cow;

use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::model::constraint::ConstraintKind;
use pgarbor_catalog::model::relation::{GeneratedKind, Persistence, RelKind};
use pgarbor_catalog::{CatalogTxn, DropBehavior, StoredExpr};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::inherit::{attribute_map, map_columns};
use pgarbor_sql::binder::context::ExprCtx;
use pgarbor_sql::binder::stored::bind_stored_default;
use pgarbor_sql::binder::{BindContext, BindSession, Binder};
use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundExpr, DetachMode};
use pgarbor_sql::SourceMap;

use crate::context::ExecContext;
use crate::ddl_followup::ColumnRewrite;
use crate::runtime::{Executor, Runtime};

fn invalid_table_definition(msg: String) -> PgError {
    PgError::new(pgarbor_common::SqlState::INVALID_TABLE_DEFINITION, msg)
}

/// tablecmds.c top-level inheritance rules: inherited columns and constraints of a
/// child cannot be dropped, renamed or retyped from the child. Recursion downwards is
/// `pgarbor_catalog::ddl::recurse`.
pub(super) fn check_inheritance(ddl: &mut CatalogTxn<'_>, table: Oid, cmd: &AlterTableCmd, only: bool) -> Result<()> {
    let snap = ddl.snapshot()?;
    let Some(rel) = snap.relation(table) else { return Ok(()) };
    let inherited_col = |name: &str| rel.column_by_name(name).is_some_and(|c| c.inh_count > 0);
    let con_of = |name: &str| snap.constraints_of(table).into_iter().find(|c| c.name == name).map(|c| c.inh_count);
    match cmd {
        AlterTableCmd::DropColumn { name, .. } if inherited_col(name) => {
            return Err(invalid_table_definition(format!("cannot drop inherited column \"{name}\"")));
        }
        AlterTableCmd::AlterColumnType { column, .. } if inherited_col(column) => {
            return Err(invalid_table_definition(format!("cannot alter inherited column \"{column}\"")));
        }
        AlterTableCmd::DropConstraint { name, .. } if con_of(name).is_some_and(|n| n > 0) => {
            return Err(invalid_table_definition(format!(
                "cannot drop inherited constraint \"{name}\" of relation \"{}\"",
                rel.name
            )));
        }
        // Only CHECK and NOT NULL names are tied to the parent's (PG `rename_constraint_internal`);
        // a partition's own index or foreign-key constraint may be renamed.
        AlterTableCmd::RenameConstraint { old, .. }
            if snap.constraints_of(table).into_iter().any(|c| {
                c.name == *old
                    && c.inh_count > 0
                    && !c.no_inherit
                    && matches!(c.kind, ConstraintKind::Check | ConstraintKind::NotNull)
            }) =>
        {
            return Err(invalid_table_definition(format!("cannot rename inherited constraint \"{old}\"")));
        }
        _ => {}
    }
    // Foreign keys of a partitioned table apply to its partitions without per-partition rows, and are
    // not inherited by plain inheritance children: ALTER CONSTRAINT changes the named table's row only.
    if only && rel.kind == RelKind::PartitionedTable {
        match cmd {
            AlterTableCmd::AddConstraint(pgarbor_catalog::ddl::spec::ConstraintSpec {
                kind: ConstraintSpecKind::ForeignKey { ref_table, .. },
                ..
            }) => {
                let referenced = snap.relation(*ref_table).unwrap_or(rel);
                return Err(PgError::new(
                    pgarbor_common::SqlState::WRONG_OBJECT_TYPE,
                    format!(
                        "cannot use ONLY for foreign key on partitioned table \"{}\" referencing relation \"{}\"",
                        rel.name, referenced.name
                    ),
                ));
            }
            AlterTableCmd::AlterConstraint { inherit: None, .. } => {
                return Err(invalid_table_definition("constraint must be altered in child tables too".into())
                    .with_hint("Do not specify the ONLY keyword."));
            }
            _ => {}
        }
    }
    Ok(())
}

/// ALTER COLUMN TYPE on `table` and every inheritor (tablecmds.c `ATPrepAlterColumnType`).
fn alter_column_type_tree(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    only: bool,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
) -> Result<()> {
    let AlterTableCmd::AlterColumnType { column, using, needs_rewrite, new_default, inheritor_defaults, .. } = cmd else {
        return Err(PgError::internal("not an ALTER COLUMN TYPE command"));
    };
    let below = ddl.inheritors_with_parents(table)?;
    if only && !below.is_empty() {
        return Err(invalid_table_definition(format!(
            "type of inherited column \"{column}\" must be changed in child tables too"
        )));
    }
    let snap = ddl.snapshot()?;
    let using = using.as_ref().filter(|_| *needs_rewrite);
    let mut children = Vec::with_capacity(below.len());
    for (child, parents) in below {
        let (Some(parent), Some(rel)) = (snap.relation(table), snap.relation(child)) else {
            return Err(PgError::internal(format!("relation {child} missing during ALTER TABLE")));
        };
        let sources = rel.column_by_name(column).map_or(0, |c| usize::try_from(c.inh_count).unwrap_or(0));
        if sources > parents {
            return Err(invalid_table_definition(format!(
                "cannot alter inherited column \"{column}\" of relation \"{}\"",
                rel.name
            )));
        }
        // The bound USING expression reads rows in the parent's column layout.
        let expr = match using {
            Some(e) => Some(map_columns(e.clone(), 1, &attribute_map(parent, rel))?),
            None => None,
        };
        let default = inheritor_defaults.iter().find(|(oid, _)| *oid == child).map(|(_, d)| Some(d.clone()));
        children.push((child, expr, default));
    }
    alter_column_type_one(ddl, table, cmd, using.cloned(), new_default.clone(), rewrites)?;
    for (child, expr, default) in children {
        alter_column_type_one(ddl, child, cmd, expr, default, rewrites)?;
    }
    Ok(())
}

fn alter_column_type_one(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    using: Option<BoundExpr>,
    default: Option<Option<StoredExpr>>,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
) -> Result<()> {
    let AlterTableCmd::AlterColumnType { column, new_type, new_collation, new_ndims, needs_rewrite, .. } = cmd else {
        return Err(PgError::internal("not an ALTER COLUMN TYPE command"));
    };
    let spec = pgarbor_catalog::ddl::alter_table::AlterColumnTypeSpec {
        new_type: *new_type,
        new_collation: *new_collation,
        new_ndims: *new_ndims,
        new_default: default,
        needs_rewrite: *needs_rewrite,
    };
    ddl.alter_column_type(table, column, spec)?;
    if *needs_rewrite {
        let (attnum, _) = column_info(ddl, table, column)?;
        let expr =
            using.ok_or_else(|| PgError::internal("ALTER COLUMN TYPE needs a row rewrite but has no USING expression"))?;
        rewrites.push((table, ColumnRewrite::Using { attnum, expr }));
    }
    Ok(())
}

/// Command tag for an ALTER keyword (same mapping as `BoundStatement::tag`).
pub(super) fn alter_tag(keyword: AlterRelKeyword) -> &'static str {
    match keyword {
        AlterRelKeyword::Table => "ALTER TABLE",
        AlterRelKeyword::View => "ALTER VIEW",
        AlterRelKeyword::MaterializedView => "ALTER MATERIALIZED VIEW",
        AlterRelKeyword::Index => "ALTER INDEX",
        AlterRelKeyword::Sequence => "ALTER SEQUENCE",
        AlterRelKeyword::ForeignTable => "ALTER FOREIGN TABLE",
        AlterRelKeyword::Type => "ALTER TYPE",
    }
}

/// `CASCADE` -> `DropBehavior::Cascade`, otherwise `RESTRICT`.
fn behavior(cascade: bool) -> DropBehavior {
    if cascade {
        DropBehavior::Cascade
    } else {
        DropBehavior::Restrict
    }
}

/// Attnum and stored-generated flag of `column` in the catalog as it is inside the open DDL
/// statement (so it sees the statement's own earlier changes).
fn column_info(ddl: &mut CatalogTxn<'_>, table: Oid, column: &str) -> Result<(i16, bool)> {
    let snap = ddl.snapshot()?;
    let rel = snap
        .relation(table)
        .ok_or_else(|| PgError::internal(format!("relation {table} missing during ALTER TABLE")))?;
    let col = rel
        .column_by_name(column)
        .ok_or_else(|| PgError::internal(format!("column \"{column}\" missing during ALTER TABLE")))?;
    Ok((col.attnum, matches!(col.generated, Some(GeneratedKind::Stored))))
}

/// The row rewrite an ADD COLUMN needs, mirroring the catalog's `add_column` branch order: a generated
/// column (STORED only), else a serial or identity column, else a volatile default (the catalog emits
/// `RewriteTable` for each of these). Constant defaults and VIRTUAL generated columns need none.
fn add_column_rewrite(spec: &ColumnSpec, attnum: i16) -> Option<ColumnRewrite> {
    if let Some(g) = &spec.generated {
        return if matches!(g.kind, GeneratedKind::Stored) {
            Some(ColumnRewrite::Generated { attnum })
        } else {
            None
        };
    }
    if spec.serial.is_some() || spec.identity.is_some() || spec.default_is_volatile {
        Some(ColumnRewrite::FromDefault { attnum })
    } else {
        None
    }
}

/// `ADD COLUMN` with a stable default, its value computed: existing rows read it as the column's missing
/// value (PG `ATExecAddColumn`). Other commands are returned as they are.
pub(super) fn with_missing_value<'c>(cx: &mut ExecContext, table: Oid, cmd: &'c AlterTableCmd) -> Result<Cow<'c, AlterTableCmd>> {
    let AlterTableCmd::AddColumn { spec, if_not_exists } = cmd else { return Ok(Cow::Borrowed(cmd)) };
    // If the column already exists, `alter_add_column` reports 42701 before evaluating any default.
    if cx.se.env.snapshot().relation(table).is_some_and(|r| r.column_by_name(&spec.name).is_some()) {
        return Ok(Cow::Borrowed(cmd));
    }
    // A constrained domain's values are checked as the rows are rewritten, not ahead of them.
    if cx.se.env.snapshot().is_constrained_domain(spec.type_id.oid) {
        return Ok(Cow::Borrowed(cmd));
    }
    if !spec.default_is_stable {
        return Ok(Cow::Borrowed(cmd));
    }
    let expr = {
        let env = cx.se.stored_text_env();
        let bctx = BindContext {
            env: &env,
            session: BindSession { database: cx.se.services.database_name() },
            io_config: cx.se.io.clone(),
            statement_timestamp: cx.se.statement_ts,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(spec.default.as_ref().map_or("", |d| &d.sql));
        let mut b = Binder::new(&bctx, &src);
        let of_type = || pgarbor_sql::binder::target_table::type_default(&b, spec.type_id.oid);
        let Some(stored) = spec.default.clone().or_else(of_type) else { return Ok(Cow::Borrowed(cmd)) };
        bind_stored_default(&mut b, &stored, table, ExprCtx::column_default(), &spec.name, spec.type_id)?
    };
    let value = crate::eval::eval_standalone(cx, &expr, &[])?;
    let mut spec = spec.clone();
    spec.fast_default = pgarbor_types::io::output_opt(&cx.se.io_ctx(), spec.type_id, &value)?;
    Ok(Cow::Owned(AlterTableCmd::AddColumn { spec, if_not_exists: *if_not_exists }))
}

/// Validate the partition bound of `CREATE TABLE ... PARTITION OF` before `run_ddl` when the
/// parent uses a non-default operator class comparison function, so the comparison can run through
/// an [`Executor`] calling `call_support_proc`.
pub(super) fn prevalidate_create_partition_bound(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<Vec<(Oid, Oid, String)>> {
    let Some(of) = &spec.extra.partition_of else {
        return Ok(Vec::new());
    };
    if !pgarbor_catalog::ddl::partitioned::has_custom_partition_cmp(&cx.se.env, of.parent) {
        return Ok(Vec::new());
    }
    if cx.se.env.snapshot().class_in_namespace(spec.namespace, &spec.name).is_some() {
        return Ok(Vec::new());
    }
    let env = cx.se.env.clone();
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let check = pgarbor_catalog::ddl::partitioned::PartitionBoundCheck {
        table: None,
        name: &spec.name,
        parent: of.parent,
        bound: &of.bound,
        positions: &of.positions,
        extra: &[],
    };
    pgarbor_catalog::ddl::partitioned::check_partition_bound_with(
        &env,
        &check,
        &mut |proc, collation, ty, a, b| crate::partition::call_cmp_proc(&mut ex, proc, collation, ty, a, b),
    )?;
    Ok(vec![(of.parent, spec.namespace, spec.name.clone())])
}

/// Validate the partition bound of each `ALTER TABLE ... ATTACH PARTITION` before `run_ddl` when
/// the parent uses a non-default operator class comparison function, so comparisons run through an
/// [`Executor`] calling `call_support_proc`.
pub(super) fn prevalidate_attach_partition_bounds(
    cx: &mut ExecContext,
    commands: &[(Oid, &AlterTableCmd)],
) -> Result<Vec<(Oid, Oid, String)>> {
    let mut validated = Vec::new();
    let mut extra: std::collections::HashMap<Oid, Vec<(String, pgarbor_catalog::partition::ResolvedBound)>> =
        std::collections::HashMap::new();
    for &(parent, cmd) in commands {
        let AlterTableCmd::AttachPartition { child, of } = cmd else { continue };
        if !pgarbor_catalog::ddl::partitioned::has_custom_partition_cmp(&cx.se.env, parent) {
            continue;
        }
        let Some((child_ns, child_name)) = ({
            let snap = cx.se.env.snapshot();
            let (Some(prel), Some(crel)) = (snap.relation(parent), snap.relation(*child)) else { continue };
            if prel.detach_pending
                || crel.detach_pending
                || !matches!(crel.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable)
                || crel.partition_of.is_some()
                || crel.of_type.is_some()
                || !crel.inherits.is_empty()
                || *child == parent
                || snap.inheritance_tree(*child).contains(&parent)
            {
                continue;
            }
            let same_cols = crel.columns.iter().filter(|c| !c.dropped).all(|c| prel.column_by_name(&c.name).is_some())
                && prel.columns.iter().filter(|c| !c.dropped).all(|p| {
                    crel.column_by_name(&p.name)
                        .is_some_and(|c| c.type_id == p.type_id && c.collation == p.collation)
                });
            if !same_cols {
                continue;
            }
            Some((crel.namespace, crel.name.clone()))
        }) else {
            continue;
        };
        let env = cx.se.env.clone();
        let siblings = extra.get(&parent).map(Vec::as_slice).unwrap_or(&[]);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        let check = pgarbor_catalog::ddl::partitioned::PartitionBoundCheck {
            table: Some(*child),
            name: &child_name,
            parent,
            bound: &of.bound,
            positions: &of.positions,
            extra: siblings,
        };
        let (resolved, _) = pgarbor_catalog::ddl::partitioned::check_partition_bound_with(
            &env,
            &check,
            &mut |proc, collation, ty, a, b| crate::partition::call_cmp_proc(&mut ex, proc, collation, ty, a, b),
        )?;
        extra.entry(parent).or_default().push((child_name.clone(), resolved));
        validated.push((parent, child_ns, child_name));
    }
    Ok(validated)
}

/// Apply one ALTER TABLE sub-command to the open catalog statement (module docs).
pub(super) fn apply_command(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    only: bool,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
) -> Result<()> {
    match cmd {
        AlterTableCmd::EnableTrigger { .. } => return Err(PgError::internal("trigger command reached apply_command")),
        AlterTableCmd::SetRuleEnabled { .. } => return Err(PgError::internal("rule command reached apply_command")),
        AlterTableCmd::ForeignOptions { .. } => return Err(PgError::internal("foreign options command reached apply_command")),
        AlterTableCmd::AddColumn { spec, if_not_exists } => {
            let before = ddl.env()?;
            for (relation, attnum) in ddl.alter_add_column(table, spec, *if_not_exists, only)? {
                let snap = ddl.snapshot()?;
                // PG `ATExecAddColumn`: a domain with constraints needs every row's value checked.
                let checked = spec.generated.is_none() && snap.is_constrained_domain(spec.type_id.oid);
                let rewrite = add_column_rewrite(spec, attnum).or(checked.then_some(ColumnRewrite::FromDefault { attnum }));
                if let Some(rw) = rewrite {
                    rewrites.push((relation, rw));
                }
            }
            ddl.reprint_queries_over(&before, table, &pgarbor_sql::rewrite::SqlExprRewriter)?;
        }
        AlterTableCmd::DropColumn { name, cascade, missing_ok } => {
            let before = ddl.env()?;
            ddl.alter_drop_column(table, name, behavior(*cascade), *missing_ok, only)?;
            ddl.reprint_queries_over(&before, table, &pgarbor_sql::rewrite::SqlExprRewriter)?;
        }
        AlterTableCmd::RenameColumn { old, new } => {
            ddl.alter_rename_column(table, old, new, only, &pgarbor_sql::rewrite::SqlExprRewriter)?;
        }
        AlterTableCmd::AlterColumnType { .. } => alter_column_type_tree(ddl, table, cmd, only, rewrites)?,
        AlterTableCmd::SetDefault { column, expr } => {
            ddl.set_column_default(table, column, expr.clone())?;
            if !only {
                for child in ddl.snapshot()?.inheritance_tree(table).into_iter().skip(1).collect::<Vec<_>>() {
                    ddl.set_column_default(child, column, expr.clone())?;
                }
            }
        }
        AlterTableCmd::SetNotNull { column } => {
            ddl.alter_set_not_null(table, column, only)?;
        }
        AlterTableCmd::DropNotNull { column } => {
            ddl.alter_drop_not_null(table, column, only)?;
        }
        AlterTableCmd::AddIdentity { column, identity } => {
            ddl.alter_add_identity(table, column, identity, only)?;
        }
        AlterTableCmd::SetIdentity { column, kind, options } => {
            ddl.alter_set_identity(table, column, *kind, options, only)?;
        }
        AlterTableCmd::DropIdentity { column, missing_ok } => {
            ddl.alter_drop_identity(table, column, *missing_ok, only)?;
        }
        AlterTableCmd::AttachPartition { child, of } => ddl.attach_partition(table, *child, of)?,
        AlterTableCmd::AttachIndexPartition { index } => ddl.attach_index_partition(table, *index)?,
        AlterTableCmd::SetExpression { column, expr } => {
            for (relation, attnum) in ddl.alter_set_expression(table, column, expr.clone(), only)? {
                if column_info(ddl, relation, column)?.1 {
                    rewrites.push((relation, ColumnRewrite::Generated { attnum }));
                }
            }
        }
        AlterTableCmd::DropExpression { column, missing_ok } => {
            ddl.alter_drop_expression(table, column, *missing_ok, only)?;
        }
        AlterTableCmd::SetColumnAttribute { column, attr } => {
            ddl.alter_column_attribute(table, column, attr, only)?;
        }
        AlterTableCmd::AddConstraint(spec) => {
            ddl.alter_add_constraint(table, spec, only)?;
        }
        AlterTableCmd::DropConstraint { name, cascade, missing_ok } => {
            ddl.alter_drop_constraint(table, name, behavior(*cascade), *missing_ok, only)?;
        }
        AlterTableCmd::RenameConstraint { old, new } => {
            ddl.alter_rename_constraint(table, old, new, only)?;
        }
        AlterTableCmd::ValidateConstraint { name } => {
            ddl.alter_validate_constraint(table, name, only)?;
        }
        AlterTableCmd::AlterConstraint { name, deferrable, initially_deferred, enforced, inherit } => {
            ddl.alter_constraint(table, name, *deferrable, *initially_deferred, *enforced, *inherit)?;
        }
        AlterTableCmd::SetOptions { set, reset } => {
            ddl.set_relation_options(table, set, reset)?;
        }
        AlterTableCmd::SetLogged(logged) => {
            // `SetLogged(true)` = SET LOGGED, `false` = SET UNLOGGED.
            let persistence = if *logged { Persistence::Permanent } else { Persistence::Unlogged };
            ddl.set_persistence(table, persistence)?;
        }
        AlterTableCmd::SetTablespace(_) => return Err(PgError::internal("tablespace command reached apply_command")),
        AlterTableCmd::SetAccessMethod(_) => return Err(PgError::internal("access method command reached apply_command")),
        AlterTableCmd::ReplicaIdentity(setting) => {
            ddl.set_replica_identity(table, setting)?;
        }
        AlterTableCmd::RowSecurity { enable, force } => {
            // Policies are enforced by the binder (pgarbor_sql::binder::rls, amendment pgarbor-exec-merge-wco-rls).
            ddl.set_row_security(table, *enable, *force)?;
        }
        AlterTableCmd::OfType(of) => ddl.set_of_type(table, *of)?,
        AlterTableCmd::Inherit { parent, inherit } => {
            if *inherit {
                ddl.add_inherit(table, *parent)?;
            } else {
                ddl.drop_inherit(table, *parent)?;
            }
        }
        AlterTableCmd::DetachPartition { partition, mode } => {
            match mode {
                DetachMode::Plain => ddl.detach_partition(table, *partition)?,
                DetachMode::Concurrently => ddl.detach_partition_concurrently(table, *partition)?,
                DetachMode::Finalize => ddl.finalize_detach_partition(table, *partition)?,
            }
        }
        AlterTableCmd::OnTypedTable { table, cmd } => apply_command(ddl, *table, cmd, only, rewrites)?,
        AlterTableCmd::ClusterOn { index } => {
            // cluster.c `mark_index_clustered`: the chosen index gets the flag, its siblings lose it.
            let changes: Vec<(Oid, bool)> = ddl
                .snapshot()?
                .indexes_of(table)
                .into_iter()
                .filter(|i| i.clustered != (Some(i.oid) == *index))
                .map(|i| (i.oid, Some(i.oid) == *index))
                .collect();
            for (oid, flag) in changes {
                ddl.update_index(oid, |i| {
                    i.clustered = flag;
                    Ok(())
                })?;
            }
        }
    }
    Ok(())
}
