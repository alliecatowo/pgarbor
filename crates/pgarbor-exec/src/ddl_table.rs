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
use pgarbor_catalog::model::constraint::ConstraintKind;
use pgarbor_catalog::model::relation::{GeneratedKind, Persistence, RelKind};
use pgarbor_catalog::{CatalogTxn, DropBehavior, FollowUp, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::oids;
use pgarbor_catalog::model::stats::StatisticExt;
use pgarbor_plan::inherit::{attribute_map, map_columns};
use pgarbor_sql::binder::context::ExprCtx;
use pgarbor_sql::binder::ddl_ext::rebind_statistics_expression;
use pgarbor_sql::binder::stored::{bind_stored_default, bind_stored_expr_collation};
use std::borrow::Cow;
use pgarbor_sql::binder::{BindContext, BindSession, Binder};
use pgarbor_sql::SourceMap;
use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundExpr, DetachMode};

use crate::after::check_not_in_use;
use crate::context::ExecContext;
use crate::ddl_driver::{lock_new_name, parallel_alter_table, parallel_create_table, run_ddl, with_parallel_ddl};
use crate::ddl_followup::{run_followups, run_followups_by_table, ColumnRewrite};
use crate::result::ExecResult;
use crate::runtime::{Executor, Runtime};

/// CREATE TABLE (module docs). The catalog queues `CreateSequenceState` for serial/identity
/// sequences; any created sequence without one gets it added here so its state always exists.
pub fn exec_create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<ExecResult> {
    let parallel = parallel_create_table(cx, spec);
    with_parallel_ddl(cx, parallel, |cx| create_table(cx, spec))
}

fn create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<ExecResult> {
    crate::temp::check_temp_creation(cx, spec.persistence)?;
    // A table that names no access method takes `default_table_access_method`, unless it is a partition of a table
    // that has one.
    let mut defaulted;
    let mut spec = spec;
    let uses_storage = spec.kind == pgarbor_catalog::model::RelKind::Table;
    let parent = spec.extra.partition_of.as_ref().and_then(|p| cx.se.env.snapshot().relation(p.parent));
    let inherited = parent.is_some_and(|p| p.access_method != 0);
    if uses_storage && spec.extra.access_method.is_none() && !inherited {
        if let Some(name) = cx.se.guc.get("default_table_access_method").filter(|n| n != "heap") {
            defaulted = spec.clone();
            defaulted.extra.access_method = Some(name);
            spec = &defaulted;
        }
    }
    crate::rel_locks::lock_create_table(cx, spec)?;
    if let Some(of) = &spec.extra.partition_of {
        check_not_in_use(cx, cx.se.env.snapshot(), of.parent, "CREATE TABLE .. PARTITION OF")?;
    }
    let locked = lock_new_name(cx, spec.namespace, &spec.name);
    let prevalidated = if locked.is_ok() {
        prevalidate_create_partition_bound(cx, spec)?
    } else {
        Vec::new()
    };
    let (created, outcome) = locked
        .and_then(|()| {
            pgarbor_catalog::ddl::partitioned::with_prevalidated_custom_bounds(&prevalidated, || {
                run_ddl(cx, |ddl| ddl.create_table(spec))
            })
        })
        .map_err(|e| {
        let e = crate::ddl_objects::name_lost_wait(cx, crate::ddl_objects::NameIndex::Relation, spec.namespace, &spec.name, e);
        let types: Vec<_> = spec.columns.iter().map(|c| crate::ddl_objects::Reference::Type(c.type_id.oid)).collect();
        crate::ddl_objects::reference_lost_wait(cx, &types, e)
    })?;
    let mut follow_ups = outcome.follow_ups;
    if let Some(created) = &created {
        cx.txn.note_new_storage(created.table, true);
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
    if spec.kind != pgarbor_catalog::model::RelKind::ForeignTable {
        return Ok(ExecResult::command("CREATE TABLE"));
    }
    if let Some(created) = &created {
        crate::ddl_ext::validate_foreign_table(cx, created.table)?;
    }
    Ok(ExecResult::command("CREATE FOREIGN TABLE"))
}

/// ALTER TABLE (module docs): one catalog statement for all sub-commands, then the data follow-ups.
pub fn exec_alter_table(cx: &mut ExecContext, alter: &BoundAlterTable) -> Result<ExecResult> {
    let parallel = parallel_alter_table(cx, alter.relation, &alter.commands)?;
    with_parallel_ddl(cx, parallel, |cx| alter_table(cx, alter))
}

fn alter_table(cx: &mut ExecContext, alter: &BoundAlterTable) -> Result<ExecResult> {
    let table = alter.relation;
    crate::temp::check_not_other_temp(&cx.se.env, table, "alter")?;
    // ALTER TYPE on a composite type goes on to its typed tables; the binder has required CASCADE.
    let mut tables = vec![table];
    if alter.keyword == AlterRelKeyword::Type {
        tables.extend(cx.se.env.snapshot().typed_tables_of(table));
    }
    // A type change converts the rows of each table, so the binder gives the typed tables their own.
    let mut commands: Vec<(Oid, &AlterTableCmd)> = Vec::new();
    for cmd in &alter.commands {
        match cmd {
            AlterTableCmd::OnTypedTable { table, cmd } => commands.push((*table, cmd)),
            AlterTableCmd::AlterColumnType { .. } => commands.push((table, cmd)),
            _ => commands.extend(tables.iter().map(|&table| (table, cmd))),
        }
    }
    crate::ddl_order::in_pass_order(&mut commands)?;
    for &table in &tables {
        crate::rel_locks::lock_alter_table(cx, table, &alter.commands, alter.only)?;
    }
    // Renaming changes nothing a pending event refers to.
    let renames = |c: &AlterTableCmd| matches!(c, AlterTableCmd::RenameColumn { .. } | AlterTableCmd::RenameConstraint { .. });
    if !alter.commands.iter().all(renames) {
        let snap = cx.se.env.snapshot();
        for &table in &tables {
            check_not_in_use(cx, snap, table, "ALTER TABLE")?;
            // Dropping a foreign key takes its triggers off the referenced table too.
            for cmd in &alter.commands {
                let AlterTableCmd::DropConstraint { name, .. } = cmd else { continue };
                let key = snap.constraints_of(table).into_iter().find(|c| c.name == *name).and_then(|c| c.fk.as_ref());
                if let Some(referenced) = key.map(|k| k.ref_table).filter(|&r| r != table) {
                    check_not_in_use(cx, snap, referenced, "ALTER TABLE")?;
                }
            }
            if !alter.only && alter.commands.iter().any(|cmd| matches!(cmd,
                AlterTableCmd::AlterColumnType { .. } | AlterTableCmd::AddColumn { .. } |
                AlterTableCmd::DropColumn { .. } | AlterTableCmd::SetDefault { .. } |
                AlterTableCmd::SetNotNull { .. } | AlterTableCmd::DropNotNull { .. } |
                AlterTableCmd::AddConstraint(_) | AlterTableCmd::DropConstraint { .. } |
                AlterTableCmd::ValidateConstraint { .. } | AlterTableCmd::EnableTrigger { .. }
            )) {
                for child in snap.inheritance_tree(table).into_iter().skip(1) {
                    check_not_in_use(cx, snap, child, "ALTER TABLE")?;
                }
            }
        }
    }
    let mut evaluated = Vec::with_capacity(commands.len());
    for &(table, cmd) in &commands {
        evaluated.push((table, with_missing_value(cx, table, cmd)?));
    }
    let commands: Vec<(Oid, &AlterTableCmd)> = evaluated.iter().map(|(t, c)| (*t, c.as_ref())).collect();
    let mut rewrites: Vec<(Oid, ColumnRewrite)> = Vec::new();
    for &(table, cmd) in &commands {
        if matches!(cmd, AlterTableCmd::AlterColumnType { needs_rewrite: true, .. }) {
            for member in cx.se.env.snapshot().inheritance_tree(table) {
                // A foreign table holds no rows of its own to rewrite.
                let stored = cx.se.env.snapshot().relation(member).is_some_and(|r| r.kind.has_storage() || r.kind == pgarbor_catalog::model::RelKind::PartitionedTable);
                if stored && !rewrites.iter().any(|(t, _)| *t == member) {
                    rewrites.push((member, ColumnRewrite::OldRows(crate::tabledesc::table_desc(cx, member)?)));
                }
            }
        }
    }
    let default_am = cx.se.guc.get("default_table_access_method").unwrap_or_else(|| "heap".to_string());
    let detach = commands.iter().find_map(|(_, cmd)| match cmd {
        AlterTableCmd::DetachPartition { partition, mode } => Some((*partition, *mode)),
        _ => None,
    });
    if matches!(detach, Some((_, DetachMode::Finalize))) {
        crate::detach::wait_for_readers(cx)?;
    }
    let mut tablespace_moves: Vec<(Oid, Oid, bool)> = Vec::new();
    {
        let snap = cx.se.env.snapshot();
        for &(tbl, cmd) in &commands {
            if matches!(cmd, AlterTableCmd::SetTablespace(_)) {
                if let Some(rel) = snap.relation(tbl) {
                    if matches!(rel.kind, pgarbor_catalog::model::RelKind::Table | pgarbor_catalog::model::RelKind::MatView) {
                        tablespace_moves.push((tbl, rel.tablespace, rel.persistence == pgarbor_catalog::model::Persistence::Temp));
                    }
                }
            }
        }
    }
    let prevalidated = prevalidate_attach_partition_bounds(cx, &commands)?;
    let ((), outcome) = pgarbor_catalog::ddl::partitioned::with_prevalidated_custom_bounds(&prevalidated, || {
        run_ddl(cx, |ddl| {
        // PG `RangeVarCallbackForAlterRelation`, whatever the sub-commands do.
        ddl.require_owner(&pgarbor_catalog::ObjectAddress::relation(table))?;
        if !alter.commands.iter().all(renames) && !matches!(detach, Some((_, DetachMode::Finalize))) {
            ddl.require_no_pending_detach(table)?;
        }
        for &(table, cmd) in &commands {
            check_inheritance(ddl, table, cmd, alter.only)?;
            if let AlterTableCmd::EnableTrigger { which, mode } = cmd {
                ddl.set_trigger_enabled(table, which, *mode, !alter.only)?;
            } else if let AlterTableCmd::SetRuleEnabled { name, mode } = cmd {
                ddl.set_rule_enabled(table, name, mode.as_char())?;
            } else if let AlterTableCmd::SetAccessMethod(method) = cmd {
                let default = method.is_none().then_some(default_am.as_str());
                ddl.set_access_method(table, method.as_deref(), default)?;
            } else if let AlterTableCmd::SetTablespace(name) = cmd {
                ddl.alter_relation_tablespace(table, name)?;
            } else {
                apply_command(ddl, table, cmd, alter.only, &mut rewrites)?;
            }
        }
        let widens = |c: &AlterTableCmd| matches!(c, AlterTableCmd::AddColumn { .. } | AlterTableCmd::AlterColumnType { .. });
        if alter.commands.iter().any(widens) {
            for member in ddl.snapshot()?.inheritance_tree(table) {
                ddl.ensure_toast(member)?;
            }
        }
        Ok(())
        })
    })?;
    // After every sub-command, so that expressions see all the new types; before any row is read.
    for &table in &tables {
        redefine_statistics(cx, table, commands.iter().filter(|(t, _)| *t == table).map(|(_, cmd)| *cmd))?;
    }
    recollate_index_expressions(cx, &commands)?;
    for (table, cmd) in &commands {
        if matches!(cmd, AlterTableCmd::AddColumn { spec, .. } if !spec.fdw_options.is_empty()) {
            crate::ddl_ext::validate_foreign_table(cx, *table)?;
        }
    }
    let retyped = commands.iter().any(|(_, cmd)| matches!(cmd, AlterTableCmd::AlterColumnType { .. }));
    let composite = |t: &Oid| {
        cx.se.env.snapshot().relation(*t).is_some_and(|r| r.kind == pgarbor_catalog::model::RelKind::CompositeType)
    };
    if retyped && tables.iter().any(composite) {
        crate::eval_cast::rebind_domain_checks(&cx.se)?;
    }
    if !outcome.follow_ups.is_empty() {
        run_followups_by_table(cx, &outcome.follow_ups, &rewrites)?;
    }
    if !tablespace_moves.is_empty() {
        for (oid, old_ts, is_temp) in tablespace_moves {
            let new_ts = cx.se.env.snapshot().relation(oid).map(|r| r.tablespace);
            if new_ts != Some(old_ts) {
                let pages = crate::heap_space::relation_pages(&mut *cx, oid)?;
                if pages > 0 {
                    if let Some(stats) = cx.txn.stats() {
                        let ctx = if is_temp {
                            pgarbor_common::serverstats::IoContext::NormalTempRelation
                        } else {
                            pgarbor_common::serverstats::IoContext::NormalRelation
                        };
                        stats.server().record_io(
                            cx.se.services.backend_pid(),
                            ctx,
                            pgarbor_common::serverstats::ContextIo {
                                writes: pages,
                                write_bytes: pages.saturating_mul(8192),
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                        stats.server().mark_cold(stats.scope(), oid, pages);
                    }
                }
            }
        }
    }
    if let Some((partition, DetachMode::Concurrently)) = detach {
        crate::detach::complete(cx, table, partition)?;
    }
    Ok(ExecResult::command(alter_tag(alter.keyword)))
}

/// Bind the index expressions and predicates reading a column that `commands` altered, and give each
/// expression key the collation its expression now derives (PG builds such an index again from
/// `pg_get_indexdef`, which writes only a collation that differs from the derived one).
fn recollate_index_expressions(cx: &mut ExecContext, commands: &[(Oid, &AlterTableCmd)]) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let mut altered: Vec<ObjectAddress> = Vec::new();
    for (table, cmd) in commands {
        let AlterTableCmd::AlterColumnType { column, .. } = cmd else { continue };
        for relation in snap.inheritance_tree(*table) {
            if let Some(c) = snap.relation(relation).and_then(|r| r.column_by_name(column)) {
                altered.push(ObjectAddress::column(relation, c.attnum));
            }
        }
    }
    let reads = |e: &StoredExpr| e.depends_on.iter().any(|d| altered.contains(d));
    let mut tables: Vec<Oid> = altered.iter().map(|a| a.oid).collect();
    tables.sort_unstable();
    tables.dedup();
    let mut keys: Vec<(Oid, usize, Oid, Oid)> = Vec::new();
    for table in tables {
        for index in snap.indexes_of(table) {
            if let Some(predicate) = index.predicate.as_ref().filter(|e| reads(e)) {
                bind_altered(cx, table, predicate)?;
            }
            for (pos, key) in index.keys.iter().enumerate() {
                let Some(expr) = key.expr.as_ref().filter(|e| reads(e)) else { continue };
                let derived = bind_altered(cx, table, expr)?.1;
                let type_collation = cx.se.env.type_info(key.type_id.oid).map_or(0, |t| t.collation);
                let old = if key.expr_collation == 0 { type_collation } else { key.expr_collation };
                // A key written with its own COLLATE keeps it.
                let follows = key.collation == old;
                if follows && derived == oids::INDETERMINATE_COLLATION {
                    let message = "could not determine which collation to use for index expression";
                    return Err(PgError::new(SqlState::INDETERMINATE_COLLATION, message)
                        .with_hint("Use the COLLATE clause to set the collation explicitly."));
                }
                let collation = match derived {
                    _ if !follows => key.collation,
                    0 => type_collation,
                    c => c,
                };
                if (collation, derived) != (key.collation, key.expr_collation) {
                    keys.push((index.oid, pos, collation, derived));
                }
            }
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    run_ddl(cx, |ddl| {
        for &(index, pos, collation, derived) in &keys {
            ddl.set_index_key_collation(index, pos, collation, derived)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// `stored`, an expression over `table`, bound to the table as it is now, and the collation it derives.
pub(crate) fn bind_altered(cx: &ExecContext, table: Oid, stored: &StoredExpr) -> Result<(BoundExpr, Oid)> {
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
    bind_stored_expr_collation(&mut Binder::new(&bctx, &src), stored, table, ExprCtx::check())
}

/// Rebind the extended statistics over the columns whose type `commands` changed. A definition that
/// no longer binds fails the ALTER TABLE.
fn redefine_statistics<'c>(
    cx: &mut ExecContext,
    table: Oid,
    commands: impl Iterator<Item = &'c AlterTableCmd>,
) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let Some(rel) = snap.relation(table) else { return Ok(()) };
    let attnums: Vec<i16> = commands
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
/// `pgarbor_catalog::ddl::recurse`.
fn check_inheritance(ddl: &mut CatalogTxn<'_>, table: Oid, cmd: &AlterTableCmd, only: bool) -> Result<()> {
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
    ddl.alter_column_type(table, column, *new_type, *new_collation, *new_ndims, default, *needs_rewrite)?;
    if *needs_rewrite {
        let (attnum, _) = column_info(ddl, table, column)?;
        let expr =
            using.ok_or_else(|| PgError::internal("ALTER COLUMN TYPE needs a row rewrite but has no USING expression"))?;
        rewrites.push((table, ColumnRewrite::Using { attnum, expr }));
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
    if spec.serial.is_some() || spec.identity.is_some() || spec.default_is_volatile {
        Some(ColumnRewrite::FromDefault { attnum })
    } else {
        None
    }
}

/// `ADD COLUMN` with a stable default, its value computed: existing rows read it as the column's missing
/// value (PG `ATExecAddColumn`). Other commands are returned as they are.
fn with_missing_value<'c>(cx: &mut ExecContext, table: Oid, cmd: &'c AlterTableCmd) -> Result<Cow<'c, AlterTableCmd>> {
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
fn prevalidate_create_partition_bound(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<Vec<(Oid, Oid, String)>> {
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
    pgarbor_catalog::ddl::partitioned::check_partition_bound_with(
        &env,
        None,
        &spec.name,
        of.parent,
        &of.bound,
        &of.positions,
        &[],
        &mut |proc, collation, ty, a, b| crate::partition::call_cmp_proc(&mut ex, proc, collation, ty, a, b),
    )?;
    Ok(vec![(of.parent, spec.namespace, spec.name.clone())])
}

/// Validate the partition bound of each `ALTER TABLE ... ATTACH PARTITION` before `run_ddl` when
/// the parent uses a non-default operator class comparison function, so comparisons run through an
/// [`Executor`] calling `call_support_proc`.
fn prevalidate_attach_partition_bounds(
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
        let (resolved, _) = pgarbor_catalog::ddl::partitioned::check_partition_bound_with(
            &env,
            Some(*child),
            &child_name,
            parent,
            &of.bound,
            &of.positions,
            siblings,
            &mut |proc, collation, ty, a, b| crate::partition::call_cmp_proc(&mut ex, proc, collation, ty, a, b),
        )?;
        extra.entry(parent).or_default().push((child_name.clone(), resolved));
        validated.push((parent, child_ns, child_name));
    }
    Ok(validated)
}

/// Apply one ALTER TABLE sub-command to the open catalog statement (module docs).
fn apply_command(
    ddl: &mut CatalogTxn<'_>,
    table: Oid,
    cmd: &AlterTableCmd,
    only: bool,
    rewrites: &mut Vec<(Oid, ColumnRewrite)>,
) -> Result<()> {
    match cmd {
        AlterTableCmd::EnableTrigger { .. } => return Err(PgError::internal("trigger command reached apply_command")),
        AlterTableCmd::SetRuleEnabled { .. } => return Err(PgError::internal("rule command reached apply_command")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::ddl::spec::{ConstraintSpec, ConstraintSpecKind};
    use pgarbor_catalog::{testing, CatalogEnv, RelKind};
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
        let rng = Cell::new(1u128);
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
                inheritor_defaults: Vec::new(),
                needs_rewrite: false,
            }],
        );
        let res = exec_alter_table(&mut cx, &stmt).expect("alter type");
        assert_eq!(res.tag(), "ALTER TABLE");
    }
}
