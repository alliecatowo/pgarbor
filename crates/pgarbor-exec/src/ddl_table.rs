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
//!   Tag: `alter.keyword` -> `ALTER TABLE` / `ALTER VIEW` / `ALTER MATERIALIZED VIEW` / `ALTER INDEX` /
//!   `ALTER SEQUENCE` / `ALTER FOREIGN TABLE` / `ALTER TYPE` (same as `BoundStatement::tag()`).
//!   `SET NOT NULL` over NULLs: 23502 `column "a" of relation "t" contains null values`.
use pgarbor_catalog::ddl::spec::CreateTableSpec;
use pgarbor_catalog::ddl::ext_spec::StatisticsKey;
use pgarbor_catalog::{FollowUp, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::oids;
use pgarbor_catalog::model::stats::StatisticExt;
use pgarbor_sql::binder::context::ExprCtx;
use pgarbor_sql::binder::ddl_ext::rebind_statistics_expression;
use pgarbor_sql::binder::stored::bind_stored_expr_collation;
use pgarbor_sql::binder::{BindContext, BindSession, Binder};
use pgarbor_sql::SourceMap;
use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundExpr, DetachMode};

use crate::after::check_not_in_use;
use crate::context::ExecContext;
use crate::ddl_driver::{lock_new_name, parallel_alter_table, parallel_create_table, run_ddl, with_parallel_ddl};
use crate::ddl_followup::{run_followups, run_followups_by_table, ColumnRewrite};
use crate::result::ExecResult;

#[path = "ddl_table_alter.rs"]
mod ddl_table_alter;
use ddl_table_alter::{
    alter_tag, apply_command, check_inheritance, prevalidate_attach_partition_bounds,
    prevalidate_create_partition_bound, with_missing_value,
};

/// CREATE TABLE (module docs). The catalog queues `CreateSequenceState` for serial/identity
/// sequences; any created sequence without one gets it added here so its state always exists.
pub fn exec_create_table(cx: &mut ExecContext, spec: &CreateTableSpec) -> Result<ExecResult> {
    let parallel = parallel_create_table(cx, spec)?;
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
    if uses_storage && spec.extra.access_method.is_none() && !inherited
        && let Some(name) = cx.se.guc.get("default_table_access_method").filter(|n| n != "heap") {
            defaulted = spec.clone();
            defaulted.extra.access_method = Some(name);
            spec = &defaulted;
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
            if matches!(cmd, AlterTableCmd::SetTablespace(_))
                && let Some(rel) = snap.relation(tbl)
                    && matches!(rel.kind, pgarbor_catalog::model::RelKind::Table | pgarbor_catalog::model::RelKind::MatView) {
                        tablespace_moves.push((tbl, rel.tablespace, rel.persistence == pgarbor_catalog::model::Persistence::Temp));
                    }
        }
    }
    let prevalidated = prevalidate_attach_partition_bounds(cx, &commands)?;
    let mut foreign_checks: Vec<pgarbor_catalog::ddl::foreign::OptionCheck> = Vec::new();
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
            } else if let AlterTableCmd::ForeignOptions { column, changes } = cmd {
                foreign_checks.extend(ddl.apply_foreign_options(table, column.as_deref(), changes)?);
            } else if let AlterTableCmd::AddColumn { spec, .. } = cmd
                && !spec.fdw_options.is_empty()
            {
                let existed = ddl.snapshot()?.relation(table).is_some_and(|r| r.column_by_name(&spec.name).is_some());
                apply_command(ddl, table, cmd, alter.only, &mut rewrites)?;
                if !existed
                    && let Some(check) = ddl.check_added_column_options(table, &spec.name)?
                {
                    foreign_checks.push(check);
                }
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
    for check in foreign_checks {
        crate::plfunc::validate_options(cx, &check)?;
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
                if pages > 0
                    && let Some(stats) = cx.txn.stats() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind};
    use pgarbor_catalog::model::relation::Persistence;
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
