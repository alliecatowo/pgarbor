//! CREATE TABLE and ALTER TABLE execution (lease EXE-33, north-star). Catalog operations:
//! `pgarbor_catalog::ddl::{table, alter_table, alter_column, constraint, index}`.
//!
//! ## `exec_create_table(cx, spec) -> ExecResult`
//! `run_ddl(cx, |ddl| ddl.create_table(&spec))`. `Ok(None)` (IF NOT EXISTS skip) -> tag `CREATE TABLE`
//! (the catalog queued the `relation "t" already exists, skipping` NOTICE). `Some(created)`: a new table
//! is empty, so no index build is needed; create the SEQUENCE STATE of every `created.sequences` entry
//! (serial/identity) through `ddl_followup::run_followups` with the outcome's follow-ups (the catalog
//! queues `CreateSequenceState`). Tag `CREATE TABLE`.
//!
//! ## `exec_alter_table(cx, alter) -> ExecResult` (`BoundAlterTable`)
//! One `run_ddl` for the WHOLE statement (single catalog version bump, atomic). Apply
//! `alter.commands` in order; each variant calls the `CatalogTxn` method named in its doc
//! (`pgarbor_sql::ir::AlterTableCmd`), passing `&pgarbor_sql::rewrite::SqlExprRewriter` where the method
//! takes an `ExprRewriter`, `DropBehavior::{Cascade, Restrict}` from the `cascade` flag.
//! Data-level work comes back as `FollowUp`s in the outcome and is executed AFTER the closure by
//! `ddl_followup::run_followups`, in order, with `ColumnRewrite`s built here:
//! * `AddColumn`: `ddl.add_column(table, &spec, if_not_exists)`; a volatile default makes the catalog emit
//!   `RewriteTable`; supply `ColumnRewrite::FromDefault{attnum}` (the attnum returned by add_column);
//!   a STORED generated column supplies `Generated{attnum}`. A constant default needs no rewrite
//!   (`Column::missing_value`).
//! * `AlterColumnType{..}`: `ddl.alter_column_type(table, &column, new_type, new_collation, new_ndims,
//!   new_default, needs_rewrite)`; if `needs_rewrite` supply `Using{attnum, expr: using}` (binder
//!   guarantees `using` is `Some` then).
//! * `AddConstraint(spec)`: `ddl.add_constraint(table, &spec)` (PK/UNIQUE queue `BuildIndex`, NOT NULL /
//!   CHECK / FK queue the matching `Validate*` unless `NOT VALID`).
//! * the remaining commands map one-to-one (`drop_column`, `rename_column(.., rewriter)`,
//!   `set_column_default`, `set_not_null`, `drop_not_null`, `add_identity`, `set_identity`,
//!   `drop_identity`, `set_generation_expression`, `drop_expression`, `set_column_attribute`,
//!   `drop_constraint`, `rename_constraint`, `validate_constraint`, `alter_constraint`,
//!   `set_relation_options`, `set_persistence`, `set_replica_identity`, `set_row_security`).
//! * DROP COLUMN needs no data work (slots stay; `DropRelationData` for dropped indexes arrives as a
//!   follow-up).
//! Tag: `alter.keyword` -> `ALTER TABLE` / `ALTER VIEW` / `ALTER MATERIALIZED VIEW` / `ALTER INDEX` /
//! `ALTER SEQUENCE` / `ALTER FOREIGN TABLE` / `ALTER TYPE` (same as `BoundStatement::tag()`).
//! `SET NOT NULL` over NULLs: 23502 `column "a" of relation "t" contains null values`.
use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::ddl::ext_spec::StatisticsKey;
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::model::constraint::ConstraintKind;
use pgarbor_catalog::model::relation::{GeneratedKind, Persistence, RelKind};
use pgarbor_catalog::{CatalogTxn, DropBehavior, FollowUp, ObjectAddress};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_catalog::model::stats::StatisticExt;
use pgarbor_sql::binder::ddl_ext::rebind_statistics_expression;
use pgarbor_sql::binder::{BindContext, BindSession, Binder};
use pgarbor_sql::SourceMap;
use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable};

use crate::after::check_no_pending_events;
use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::{run_followups, run_followups_by_table, ColumnRewrite};
use crate::result::ExecResult;

/// CREATE TABLE (module docs). The catalog queues `CreateSequenceState` for serial/identity
/// sequences; any created sequence without one gets it added here so its state always exists.
pub fn exec_create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<ExecResult> {
    crate::temp::check_temp_creation(cx, spec.persistence)?;
    crate::rel_locks::lock_create_table(cx, spec)?;
    let (created, outcome) = run_ddl(cx, |ddl| ddl.create_table(spec))?;
    let mut follow_ups = outcome.follow_ups;
    if let Some(created) = &created {
        for seq in &created.sequences {
            let present = follow_ups
                .iter()
                .any(|f| matches!(f, FollowUp::CreateSequenceState { sequence } if sequence == seq));
            if !present {
                follow_ups.push(FollowUp::CreateSequenceState { sequence: *seq });
            }
        }
    }
    if !follow_ups.is_empty() {
        run_followups(cx, &follow_ups, None, &[])?;
    }
    Ok(ExecResult::command("CREATE TABLE"))
}

/// ALTER TABLE (module docs): one catalog statement for all sub-commands, then the data follow-ups.
pub fn exec_alter_table(cx: &mut ExecContext, alter: &BoundAlterTable) -> Result<ExecResult> {
    let table = alter.relation;
    // ALTER TYPE on a composite type goes on to its typed tables; the binder has required CASCADE.
    let mut tables = vec![table];
    if alter.keyword == AlterRelKeyword::Type {
        tables.extend(cx.se.env.snapshot().typed_tables_of(table));
        if tables.len() > 1 && alter.commands.iter().any(|c| matches!(c, AlterTableCmd::AlterColumnType { .. })) {
            return Err(PgError::unimplemented("EXE-33", "changing an attribute type of a typed table"));
        }
    }
    for &table in &tables {
        crate::rel_locks::lock_alter_table(cx, table, &alter.commands, alter.only)?;
    }
    // Renaming changes nothing a pending event refers to.
    let renames = |c: &AlterTableCmd| matches!(c, AlterTableCmd::RenameColumn { .. } | AlterTableCmd::RenameConstraint { .. });
    if !alter.commands.iter().all(renames) {
        let snap = cx.se.env.snapshot();
        for &table in &tables {
            check_no_pending_events(cx, snap, table, "ALTER TABLE")?;
            if !alter.only && alter.commands.iter().any(|cmd| matches!(cmd,
                AlterTableCmd::AlterColumnType { .. } | AlterTableCmd::AddColumn { .. } |
                AlterTableCmd::DropColumn { .. } | AlterTableCmd::SetDefault { .. } |
                AlterTableCmd::SetNotNull { .. } | AlterTableCmd::DropNotNull { .. } |
                AlterTableCmd::AddConstraint(_) | AlterTableCmd::DropConstraint { .. } |
                AlterTableCmd::ValidateConstraint { .. } | AlterTableCmd::EnableTrigger { .. }
            )) {
                for child in snap.inheritance_tree(table).into_iter().skip(1) {
                    check_no_pending_events(cx, snap, child, "ALTER TABLE")?;
                }
            }
        }
    }
    let mut rewrites: Vec<(Oid, ColumnRewrite)> = Vec::new();
    let env = cx.se.env.clone();
    let bind = BindContext {
        env: &env,
        session: BindSession { database: cx.se.services.database_name() },
        io_config: cx.se.io.clone(),
        statement_timestamp: cx.se.txn_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let ((), outcome) = run_ddl(cx, |ddl| {
        for (cmd, &table) in alter.commands.iter().flat_map(|cmd| tables.iter().map(move |table| (cmd, table))) {
            check_inheritance(ddl, table, cmd, alter.only)?;
            if let AlterTableCmd::EnableTrigger { which, mode } = cmd {
                ddl.set_trigger_enabled(table, which, *mode, !alter.only)?;
            } else {
                apply_command(ddl, table, cmd, alter.only, &mut rewrites, &bind)?;
            }
        }
        Ok(())
    })?;
    // After every sub-command, so that expressions see all the new types; before any row is read.
    redefine_statistics(cx, table, &alter.commands)?;
    if !outcome.follow_ups.is_empty() {
        run_followups_by_table(cx, &outcome.follow_ups, &rewrites)?;
    }
    Ok(ExecResult::command(alter_tag(alter.keyword)))
}

/// Rebind the extended statistics over the columns whose type `commands` changed. A definition that
/// no longer binds fails the ALTER TABLE.
fn redefine_statistics(cx: &mut ExecContext, table: Oid, commands: &[AlterTableCmd]) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let Some(rel) = snap.relation(table) else { return Ok(()) };
    let attnums: Vec<i16> = commands
        .iter()
        .filter_map(|c| match c {
            AlterTableCmd::AlterColumnType { column, .. } => rel.column_by_name(column).map(|c| c.attnum),
            _ => None,
        })
        .collect();
    if attnums.is_empty() {
        return Ok(());
    }
    let affected = |s: &&StatisticExt| {
        attnums.iter().any(|a| {
            let column = ObjectAddress::column(table, *a);
            s.keys.contains(a) || s.exprs.iter().any(|e| e.depends_on.contains(&column))
        })
    };
    let mut redefined = Vec::new();
    for statistic in snap.statistics_of(table).filter(affected) {
        let mut exprs = Vec::with_capacity(statistic.exprs.len());
        for stored in &statistic.exprs {
            let env = cx.se.stored_text_env();
            let bctx = BindContext {
                env: &env,
                session: BindSession { database: cx.se.services.database_name() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.statement_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let src = SourceMap::new(&stored.sql);
            match rebind_statistics_expression(&mut Binder::new(&bctx, &src), table, stored)? {
                StatisticsKey::Expr { expr, ty, .. } => exprs.push((expr, ty)),
                _ => return Err(PgError::internal("statistics expression bound to a column")),
            }
        }
        redefined.push((statistic.oid, exprs));
    }
    if redefined.is_empty() {
        return Ok(());
    }
    run_ddl(cx, |ddl| redefined.into_iter().try_for_each(|(oid, exprs)| ddl.redefine_statistic(oid, exprs))).map(|_| ())
}

fn invalid_table_definition(msg: String) -> PgError {
    PgError::new(pgarbor_common::SqlState::INVALID_TABLE_DEFINITION, msg)
}

/// tablecmds.c top-level inheritance rules: inherited columns and constraints of a
/// child cannot be dropped, renamed or retyped from the child. Recursion downwards is
/// `pgarbor_catalog::ddl::recurse`; the commands that do not recurse yet are a leased 0A000.
fn check_inheritance(ddl: &mut CatalogTxn<'_>, table: Oid, cmd: &AlterTableCmd, only: bool) -> Result<()> {
    let snap = ddl.snapshot()?;
    let Some(rel) = snap.relation(table) else { return Ok(()) };
    let inherited_col = |name: &str| rel.column_by_name(name).is_some_and(|c| c.inh_count > 0);
    let con_of = |name: &str| snap.constraints_of(table).into_iter().find(|c| c.name == name).map(|c| c.inh_count);
    match cmd {
        AlterTableCmd::DropColumn { name, .. } if inherited_col(name) => {
            return Err(invalid_table_definition(format!("cannot drop inherited column \"{name}\"")));
        }
        AlterTableCmd::RenameColumn { old, .. } if inherited_col(old) => {
            return Err(invalid_table_definition(format!("cannot rename inherited column \"{old}\"")));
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
        AlterTableCmd::RenameConstraint { old, .. } if con_of(old).is_some_and(|n| n > 0) => {
            return Err(invalid_table_definition(format!("cannot rename inherited constraint \"{old}\"")));
        }
        _ => {}
    }
    // Foreign keys of a partitioned table apply to its partitions without per-partition rows.
    let partitioned_fk = rel.kind == RelKind::PartitionedTable
        && match cmd {
            AlterTableCmd::AddConstraint(spec) => {
                if let ConstraintSpecKind::ForeignKey { ref_table, .. } = &spec.kind {
                    if only {
                        let referenced = snap.relation(*ref_table).unwrap_or(rel);
                        return Err(PgError::new(
                            pgarbor_common::SqlState::WRONG_OBJECT_TYPE,
                            format!(
                                "cannot use ONLY for foreign key on partitioned table \"{}\" referencing relation \"{}\"",
                                rel.name, referenced.name
                            ),
                        ));
                    }
                }
                false
            }
            AlterTableCmd::AlterConstraint { name, .. } => snap
                .constraints_of(table)
                .iter()
                .any(|c| &c.name == name && c.kind == ConstraintKind::ForeignKey),
            _ => false,
        };
    // PRIMARY KEY / UNIQUE of a partitioned table: the catalog recurses into the partitions.
    let index_constraint = rel.kind == RelKind::PartitionedTable
        && match cmd {
            AlterTableCmd::AddConstraint(spec) => {
                matches!(spec.kind, ConstraintSpecKind::PrimaryKey { .. } | ConstraintSpecKind::Unique { .. })
            }
            AlterTableCmd::DropConstraint { name, .. } => snap.constraints_of(table).iter().any(|c| {
                c.name == *name && matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique)
            }),
            _ => false,
        };
    if index_constraint && only {
        return Err(PgError::unimplemented("EXE-33", "ALTER TABLE ONLY constraints on a partitioned table"));
    }
    let unrecursed = matches!(
        cmd,
        AlterTableCmd::AlterConstraint { .. }
            | AlterTableCmd::DropExpression { .. }
            | AlterTableCmd::SetExpression { .. }
    );
    if unrecursed && !partitioned_fk && !only && !snap.inheritance_children(table).is_empty() {
        return Err(PgError::unimplemented("EXE-33", "ALTER TABLE recursion into inheritance children or partitions"));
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
    bind: &BindContext,
) -> Result<()> {
    let AlterTableCmd::AlterColumnType { column, using, needs_rewrite, .. } = cmd else {
        return Err(PgError::internal("not an ALTER COLUMN TYPE command"));
    };
    let snap = ddl.snapshot()?;
    let below = snap.inheritance_tree(table).into_iter().skip(1).collect::<Vec<_>>();
    if only && !below.is_empty() {
        return Err(invalid_table_definition(format!(
            "type of inherited column \"{column}\" must be changed in child tables too"
        )));
    }
    // All direct parents contributing an inherited column must be changed by
    // this recursion. A diamond within this tree is fine; an outside parent is not.
    for child in below.iter().filter_map(|oid| snap.relation(*oid)) {
        if let Some(col) = child.column_by_name(column) {
            let changing_parents = child.inherits.iter()
                .filter(|parent| **parent == table || below.contains(parent))
                .count();
            if usize::try_from(col.inh_count).unwrap_or_default() > changing_parents {
                return Err(invalid_table_definition(format!(
                    "cannot alter inherited column \"{column}\" of relation \"{}\"", child.name
                )));
            }
        }
    }
    // The bound USING expression reads rows in the parent's column layout.
    if *needs_rewrite && using.is_some() {
        if let Some(parent) = snap.relation(table) {
            let differs = below.iter().filter_map(|c| snap.relation(*c)).any(|child| {
                parent.columns.iter().any(|p| {
                    !p.dropped && child.column_by_name(&p.name).is_none_or(|c| c.attnum != p.attnum)
                })
            });
            if differs {
                return Err(PgError::unimplemented(
                    "EXE-33",
                    "ALTER COLUMN TYPE on inheritors whose column order differs from the parent",
                ));
            }
        }
    }
    alter_column_type_one(ddl, table, cmd, rewrites)?;
    for child in below {
        let env = ddl.env()?;
        let mut child_cmd = cmd.clone();
        if let AlterTableCmd::AlterColumnType { new_default, new_type, .. } = &mut child_cmd {
            *new_default = None;
            if let Some(col) = env.snapshot().relation(child).and_then(|r| r.column_by_name(column)) {
                if let Some(default) = col.default.as_ref().filter(|_| col.type_id != *new_type) {
                    let ctx = BindContext {
                        env: &env,
                        session: bind.session.clone(),
                        io_config: bind.io_config.clone(),
                        statement_timestamp: bind.statement_timestamp,
                        declared_params: Vec::new(),
                        transform_null_equals: false,
                    };
                    let source = SourceMap::new(&default.expr.sql);
                    let mut binder = Binder::new(&ctx, &source);
                    let expr = pgarbor_sql::binder::ddl_alter::rebind_alter_column_default(
                        &mut binder, &default.expr, child, column, *new_type,
                    )?;
                    *new_default = Some(Some(expr));
                }
            }
        }
        alter_column_type_one(ddl, child, &child_cmd, rewrites)?;
    }
    Ok(())
}

fn alter_column_type_one(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
) -> Result<()> {
    let AlterTableCmd::AlterColumnType {
        column,
        new_type,
        new_collation,
        new_ndims,
        using,
        new_default,
        needs_rewrite,
    } = cmd
    else {
        return Err(PgError::internal("not an ALTER COLUMN TYPE command"));
    };
    let old_missing = if *needs_rewrite {
        let snap = ddl.snapshot()?;
        snap.relation(table)
            .and_then(|r| r.column_by_name(column))
            .and_then(|c| c.missing_value.clone().map(|m| (m, c.type_id)))
    } else {
        None
    };
    ddl.alter_column_type(table, column, *new_type, *new_collation, *new_ndims, new_default.clone(), *needs_rewrite)?;
    if *needs_rewrite {
        let (attnum, _) = column_info(ddl, table, column)?;
        let expr = using
            .clone()
            .ok_or_else(|| PgError::internal("ALTER COLUMN TYPE needs a row rewrite but has no USING expression"))?;
        rewrites.push((table, ColumnRewrite::Using { attnum, expr, old_missing }));
    }
    Ok(())
}

/// Command tag for an ALTER keyword (same mapping as `BoundStatement::tag`).
fn alter_tag(keyword: AlterRelKeyword) -> &'static str {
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
    if spec.serial.is_some() || spec.identity.is_some() || (spec.default.is_some() && spec.default_is_volatile) {
        Some(ColumnRewrite::FromDefault { attnum })
    } else {
        None
    }
}

/// Apply one ALTER TABLE sub-command to the open catalog statement (module docs).
fn apply_command(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    only: bool,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
    bind: &BindContext,
) -> Result<()> {
    match cmd {
        AlterTableCmd::EnableTrigger { .. } => return Err(PgError::internal("trigger command reached apply_command")),
        AlterTableCmd::AddColumn { spec, if_not_exists } => {
            for (relation, attnum) in ddl.alter_add_column(table, spec, *if_not_exists, only)? {
                if let Some(rw) = add_column_rewrite(spec, attnum) {
                    rewrites.push((relation, rw));
                }
            }
        }
        AlterTableCmd::DropColumn { name, cascade, missing_ok } => {
            ddl.alter_drop_column(table, name, behavior(*cascade), *missing_ok, only)?;
        }
        AlterTableCmd::RenameColumn { old, new } => {
            ddl.alter_rename_column(table, old, new, only, &pgarbor_sql::rewrite::SqlExprRewriter)?;
        }
        AlterTableCmd::AlterColumnType { .. } => alter_column_type_tree(ddl, table, cmd, only, rewrites, bind)?,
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
            ddl.add_identity(table, column, identity)?;
        }
        AlterTableCmd::SetIdentity { column, kind, options } => {
            ddl.set_identity(table, column, *kind, options)?;
        }
        AlterTableCmd::DropIdentity { column, missing_ok } => {
            ddl.drop_identity(table, column, *missing_ok)?;
        }
        AlterTableCmd::SetExpression { column, expr } => {
            ddl.set_generation_expression(table, column, expr.clone())?;
            let (attnum, stored) = column_info(ddl, table, column)?;
            if stored {
                rewrites.push((table, ColumnRewrite::Generated { attnum }));
            }
        }
        AlterTableCmd::DropExpression { column, missing_ok } => {
            ddl.drop_expression(table, column, *missing_ok)?;
        }
        AlterTableCmd::SetColumnAttribute { column, attr } => {
            ddl.set_column_attribute(table, column, attr)?;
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
        AlterTableCmd::AlterConstraint { name, deferrable, initially_deferred, enforced } => {
            ddl.alter_constraint(table, name, *deferrable, *initially_deferred, *enforced)?;
        }
        AlterTableCmd::SetOptions { set, reset } => {
            ddl.set_relation_options(table, set, reset)?;
        }
        AlterTableCmd::SetLogged(logged) => {
            // `SetLogged(true)` = SET LOGGED, `false` = SET UNLOGGED.
            let persistence = if *logged { Persistence::Permanent } else { Persistence::Unlogged };
            ddl.set_persistence(table, persistence)?;
        }
        AlterTableCmd::ReplicaIdentity(setting) => {
            ddl.set_replica_identity(table, setting)?;
        }
        AlterTableCmd::RowSecurity { enable, force } => {
            // Policies are enforced by the binder (pgarbor_sql::binder::rls, amendment pgarbor-exec-merge-wco-rls).
            ddl.set_row_security(table, *enable, *force)?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::ddl::spec::{ConstraintSpec, ConstraintSpecKind};
    use pgarbor_catalog::{testing, CatalogEnv, RelKind, StoredExpr};
    use pgarbor_common::SqlState;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;
    use std::cell::Cell;

    /// A fresh bootstrapped catalog in a `MemTxn`.
    fn setup() -> (MemTxn, CatalogEnv) {
        let (kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut txn = MemTxn::new();
        txn.kv = kv;
        (txn, env)
    }

    fn table_spec(env: &CatalogEnv, name: &str, columns: Vec<ColumnSpec>, if_not_exists: bool) -> CreateTableSpec {
        CreateTableSpec {
            namespace: env.creation_namespace().expect("namespace"),
            name: name.to_string(),
            owner: env.current_user(),
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns,
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    fn table_oid(env: &CatalogEnv, name: &str) -> Oid {
        let ns = env.creation_namespace().expect("namespace");
        env.snapshot().class_in_namespace(ns, name).expect("table exists").oid()
    }

    fn alter(table: Oid, commands: Vec<AlterTableCmd>) -> BoundAlterTable {
        BoundAlterTable { relation: table, keyword: AlterRelKeyword::Table, commands, only: false }
    }

    #[test]
    fn alter_table_recurses_into_inheritance_children() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "p", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        exec_create_table(&mut cx, &spec).expect("create parent");
        let parent = table_oid(&cx.se.env, "p");
        let mut spec = table_spec(&cx.se.env, "c", Vec::new(), false);
        spec.inherits = vec![parent];
        exec_create_table(&mut cx, &spec).expect("create child");
        let child = table_oid(&cx.se.env, "c");

        let add = AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false };
        let mut only = alter(parent, vec![add.clone()]);
        only.only = true;
        let err = exec_alter_table(&mut cx, &only).expect_err("ONLY ADD COLUMN");
        assert_eq!(err.message, "column must be added to child tables too");

        exec_alter_table(&mut cx, &alter(parent, vec![add, AlterTableCmd::SetNotNull { column: "b".to_string() }]))
            .expect("recursive ALTER");
        let snap = cx.se.env.snapshot();
        let column = snap.relation(child).and_then(|r| r.column_by_name("b")).expect("child column");
        assert_eq!((column.inh_count, column.is_local, column.not_null), (1, false, true));
    }

    #[test]
    fn alter_table_locks_a_shared_descendant_once() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let create = |cx: &mut ExecContext, name: &str, inherits: Vec<Oid>| {
            let mut spec = table_spec(&cx.se.env, name, Vec::new(), false);
            spec.inherits = inherits;
            exec_create_table(cx, &spec).expect("create table");
            table_oid(&cx.se.env, name)
        };
        let root = create(&mut cx, "root", Vec::new());
        // Stacked diamonds: two children of the previous table and one child of both.
        let mut top = root;
        for i in 0..3 {
            let left = create(&mut cx, &format!("l{i}"), vec![top]);
            let right = create(&mut cx, &format!("r{i}"), vec![top]);
            top = create(&mut cx, &format!("j{i}"), vec![left, right]);
        }

        // A fresh context, so that only the ALTER's locks are counted.
        let env = cx.se.env.clone();
        txn.relation_locks = 0;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let add = AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false };
        exec_alter_table(&mut cx, &alter(root, vec![add])).expect("recursive ALTER");
        assert_eq!(txn.relation_locks, 10, "one lock per table");
    }

    #[test]
    fn create_table_then_if_not_exists_skips_with_notice() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        let res = exec_create_table(&mut cx, &spec).expect("create table");
        assert_eq!(res.tag(), "CREATE TABLE");
        let oid = table_oid(&cx.se.env, "t");
        assert!(cx.se.env.snapshot().relation(oid).is_some());

        let again = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], true);
        let res2 = exec_create_table(&mut cx, &again).expect("create if not exists");
        assert_eq!(res2.tag(), "CREATE TABLE");
        let notes = cx.se.take_notices();
        assert!(notes.iter().any(|n| n.message == "relation \"t\" already exists, skipping"));
    }

    #[test]
    fn alter_add_column_rename_and_duplicate_error() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        exec_create_table(&mut cx, &spec).expect("create table");
        let t = table_oid(&cx.se.env, "t");

        let stmt = alter(
            t,
            vec![
                AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false },
                AlterTableCmd::RenameColumn { old: "b".into(), new: "bb".into() },
            ],
        );
        let res = exec_alter_table(&mut cx, &stmt).expect("alter table");
        assert_eq!(res.tag(), "ALTER TABLE");
        {
            let rel = cx.se.env.snapshot().relation(t).expect("relation");
            assert!(rel.column_by_name("bb").is_some());
            assert!(rel.column_by_name("b").is_none());
        }

        let dup = alter(
            t,
            vec![AlterTableCmd::AddColumn { spec: ColumnSpec::new("a", TypeId::INT4), if_not_exists: false }],
        );
        let err = exec_alter_table(&mut cx, &dup).expect_err("duplicate column must fail");
        assert_eq!(err.sqlstate, SqlState::DUPLICATE_COLUMN);
    }

    #[test]
    fn alter_add_column_constant_default_is_stored_as_missing_value() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        exec_create_table(&mut cx, &spec).expect("create table");
        let t = table_oid(&cx.se.env, "t");

        let mut d = ColumnSpec::new("d", TypeId::INT4);
        d.default = Some(StoredExpr::new("7"));
        d.fast_default = Some("7".into());
        let stmt = alter(t, vec![AlterTableCmd::AddColumn { spec: d, if_not_exists: false }]);
        exec_alter_table(&mut cx, &stmt).expect("add column with constant default");
        let rel = cx.se.env.snapshot().relation(t).expect("relation");
        assert!(rel.column_by_name("d").expect("d").missing_value.is_some());
    }

    #[test]
    fn alter_add_not_valid_check_constraint() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        exec_create_table(&mut cx, &spec).expect("create table");
        let t = table_oid(&cx.se.env, "t");

        let check = ConstraintSpecKind::Check {
            expr: StoredExpr::new("(a > 0)"),
            columns: vec!["a".into()],
            no_inherit: false,
        };
        let mut cs = ConstraintSpec::new(check);
        cs.not_valid = true;
        let stmt = alter(t, vec![AlterTableCmd::AddConstraint(cs)]);
        let res = exec_alter_table(&mut cx, &stmt).expect("add not valid check");
        assert_eq!(res.tag(), "ALTER TABLE");
    }

    #[test]
    fn alter_column_type_using_rewrites_rows() {
        let (mut txn, env) = setup();
        let rng = Cell::new(1u64);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
        exec_create_table(&mut cx, &spec).expect("create table");
        let t = table_oid(&cx.se.env, "t");
        // The binder supplies the USING expression; a real test needs bound expressions and rows.
        let stmt = alter(
            t,
            vec![AlterTableCmd::AlterColumnType {
                column: "a".into(),
                new_type: TypeId::INT8,
                new_collation: None,
                new_ndims: 0,
                using: None,
                new_default: None,
                needs_rewrite: false,
            }],
        );
        let res = exec_alter_table(&mut cx, &stmt).expect("alter type");
        assert_eq!(res.tag(), "ALTER TABLE");
    }
}
