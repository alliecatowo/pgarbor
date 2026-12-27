//! `AlterAction` execution: every ALTER other than `ALTER TABLE` commands (lease EXE-36).
//! `exec_alter(cx, action)` = ONE `run_ddl` calling the `CatalogTxn` method named in each
//! `pgarbor_sql::ir::AlterAction` variant's doc, then follow-ups, result tag `action.tag()`.
//!
//! Notes:
//! * Renames and schema moves that change stored expression text pass `&SqlExprRewriter`
//!   (`pgarbor_sql::rewrite::SqlExprRewriter`): `rename_relation`, `set_relation_schema`, `rename_type`,
//!   `set_type_schema`, `rename_function`, `set_function_schema`.
//! * `RenameRelation` with `keyword == Index` uses `rename_index(index, new_name)`; other keywords
//!   `rename_relation(rel, name, rewriter)`.
//! * `Sequence{sequence, options, owned_by}`: `alter_sequence(seq, &options, owned_by)`; its outcome carries
//!   `RestartSequence` when RESTART was given (executed by `run_followups`).
//! * `DomainNotNull{domain, set}` returns the `(table, attnum)` columns using the domain: when
//!   `set == true` scan each table and fail with 23502 `column "a" of table "t" contains null values`
//!   (oracle-verified wording: OF TABLE, not "of relation") if a NULL exists. `AddDomainConstraint` returns `(oid, columns)`; unless `not_valid` validate the new CHECK
//!   against existing values of those columns (23514 `column "a" of table "t" contains values that
//!   violate the new constraint`, oracle-verified). `ValidateDomainConstraint` likewise.
//! * `AddEnumValue`, `RenameEnumValue`, `AlterTypeOwner`, `FunctionAttrs`, `Role`, `RenameRole`, `RoleConfig`,
//!   `RenameDatabase`, `DatabaseOwner`, `DatabaseConfig`, `DatabaseOptions`, `Owner`, `SchemaOwner`,
//!   `RenameSchema`, `IndexOptions`, `ViewOptions`, `DomainDefault`, `RelationOwner`: direct calls.
//! `ALTER TYPE ... ADD VALUE` inside a transaction block is allowed in PG >= 12 (the new label cannot be
//! used until commit; not enforced in v1).
//!
//! Domain validation (PG 18.6 `commands/typecmds.c`, `validateDomainNotNullConstraint` and
//! `validateDomainCheckConstraint`): NULL column values are skipped by CHECK validation (a NULL passes a
//! CHECK), and a NOT NULL validation fails on the first NULL. The scans read the transaction view through
//! `rowstore::HeapCursor` and evaluate the CHECK expression with `eval::eval` on the same executor.
//! The CHECK text refers to the domain value as `VALUE`; it is bound once per statement over a synthetic
//! one-column scope named `value` of the domain's base type (`tabledesc::columns_to_input_refs` turns it
//! into `InputRef(0)`), mirroring the binding recipe of `eval_cast` (module docs there).
use pgarbor_catalog::ddl::typedef::{domain_check_locks, DomainCheck};
use pgarbor_catalog::model::types::TypeDef;
use pgarbor_catalog::partition::{self, PartitionBound};
use pgarbor_catalog::CatalogEnv;
use pgarbor_types::context::IoCtx;
use pgarbor_types::io;
use pgarbor_catalog::{CatalogTxn, DropBehavior, RelKind, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::expr::bind_expr;
use pgarbor_sql::binder::stored::table_expr_scope;
use pgarbor_sql::binder::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::ir::{AlterAction, AlterRelKeyword, BoundExpr, ConfigChange};
use pgarbor_sql::rewrite::SqlExprRewriter;
use pgarbor_sql::{parse_expr_text, SourceMap};
use pgarbor_types::{enum_type, Datum, TypeEnv, TypeId};

use crate::context::{ExecContext, ParameterRights};
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::ddl_objects::routine_config;
use crate::eval;
use crate::index_maint;
use crate::result::ExecResult;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{build_table_desc, columns_to_input_refs, table_desc, TableDesc};

/// Execute one non-table ALTER statement (module docs).
/// The relation lock of an `ALTER` that is not an `ALTER TABLE` command list (PG `RenameRelation`,
/// `AlterRelationNamespace`, `ATExecChangeOwner`, `AlterSequence`).
fn lock_altered(cx: &mut ExecContext, action: &AlterAction) -> Result<()> {
    use pgarbor_core::locks::LockMode;
    let (relation, mode) = match action {
        AlterAction::RenameRelation { rel, keyword: AlterRelKeyword::Index, .. } => (*rel, LockMode::ShareUpdateExclusive),
        AlterAction::RenameRelation { rel, .. }
        | AlterAction::SetRelationSchema { rel, .. }
        | AlterAction::RelationOwner { rel, .. } => (*rel, LockMode::AccessExclusive),
        AlterAction::IndexOptions { index, .. } | AlterAction::IndexStatistics { index, .. } => {
            (*index, LockMode::ShareUpdateExclusive)
        }
        AlterAction::ViewOptions { view, .. } => (*view, LockMode::AccessExclusive),
        AlterAction::Sequence { sequence, .. } => (*sequence, LockMode::ShareRowExclusive),
        _ => return Ok(()),
    };
    crate::rel_locks::lock_relation(cx, relation, mode)
}

/// The table locks of an `ALTER DOMAIN` that checks stored values: SHARE on every table that stores the
/// domain, held to the end of the transaction, so no writer is at work while the values are read and each later
/// one sees the constraint. Taken before the catalog is touched: a writer waited for may change it too.
fn lock_domain_users(cx: &mut ExecContext, action: &AlterAction) -> Result<()> {
    use pgarbor_core::locks::LockMode;
    let (domain, check) = match action {
        AlterAction::DomainNotNull { domain, set: true, .. } => (*domain, DomainCheck::SetNotNull),
        AlterAction::AddDomainConstraint { domain, spec } if !spec.not_valid => {
            (*domain, DomainCheck::Add(spec.name.as_deref()))
        }
        AlterAction::ValidateDomainConstraint { domain, name } => (*domain, DomainCheck::Validate(name)),
        _ => return Ok(()),
    };
    for (table, momentary) in domain_check_locks(&cx.se.env, domain, check) {
        crate::rel_locks::lock_relation(cx, table, LockMode::Share)?;
        if momentary {
            cx.txn.unlock_relation(table, LockMode::Share)?;
        }
    }
    Ok(())
}

pub fn exec_alter(cx: &mut ExecContext, action: &AlterAction) -> Result<ExecResult> {
    let rw = SqlExprRewriter;
    lock_altered(cx, action)?;
    lock_domain_users(cx, action)?;
    match action {
        AlterAction::Routine { tag, inner } => {
            exec_alter(cx, inner)?;
            return Ok(ExecResult::command(*tag));
        }
        AlterAction::RenameRelation { rel, new_name, keyword } => {
            let rel = *rel;
            if *keyword == AlterRelKeyword::Index {
                run_plain(cx, |d| d.rename_index(rel, new_name))?;
            } else {
                run_plain(cx, |d| d.rename_relation(rel, new_name, &rw))?;
            }
        }
        AlterAction::SetRelationSchema { rel, new_schema, keyword: _ } => {
            let (rel, new_schema) = (*rel, *new_schema);
            run_plain(cx, |d| d.set_relation_schema(rel, new_schema, &rw))?;
        }
        AlterAction::RelationOwner { rel, new_owner, keyword: _ } => {
            let (rel, new_owner) = (*rel, *new_owner);
            crate::after::check_not_in_use(cx, cx.se.env.snapshot(), rel, "ALTER TABLE")?;
            run_plain(cx, |d| d.alter_relation_owner(rel, new_owner))?;
        }
        AlterAction::IndexOptions { index, set, reset } => {
            let index = *index;
            run_plain(cx, |d| d.alter_index_options(index, set, reset))?;
        }
        AlterAction::IndexStatistics { index, column, target } => {
            let (index, target) = (*index, *target);
            run_plain(cx, |d| d.set_index_statistics(index, column, target))?;
        }
        AlterAction::ViewOptions { view, set, reset } => {
            let view = *view;
            run_plain(cx, |d| d.set_view_options(view, set, reset))?;
        }
        AlterAction::Sequence { sequence, options, owned_by } => {
            let sequence = *sequence;
            let owned_by = *owned_by;
            crate::temp::check_not_other_temp(&cx.se.env, sequence, "access")?;
            let ((), outcome) = run_ddl(cx, |d| d.alter_sequence(sequence, options, owned_by))?;
            run_followups(cx, &outcome.follow_ups, None, &[])?;
        }
        AlterAction::RenameSchema { old, new } => {
            run_plain(cx, |d| d.rename_schema(old, new, &rw))?;
        }
        AlterAction::SchemaOwner { name, new_owner } => {
            let new_owner = *new_owner;
            run_plain(cx, |d| d.alter_schema_owner(name, new_owner))?;
        }
        AlterAction::RenameType { ty, new_name } => {
            let ty = *ty;
            run_plain(cx, |d| d.rename_type(ty, new_name, &rw))?;
        }
        AlterAction::SetTypeSchema { ty, new_schema } | AlterAction::SetDomainSchema { ty, new_schema } => {
            let (ty, new_schema) = (*ty, *new_schema);
            run_plain(cx, |d| d.set_type_schema(ty, new_schema, &rw))?;
        }
        AlterAction::TypeOwner { ty, new_owner } => {
            let (ty, new_owner) = (*ty, *new_owner);
            run_plain(cx, |d| d.alter_type_owner(ty, new_owner))?;
        }
        AlterAction::AddEnumValue { ty, label, position, if_not_exists } => {
            let ty = *ty;
            let if_not_exists = *if_not_exists;
            run_plain(cx, |d| d.add_enum_value(ty, label, position, if_not_exists).map(|_added| ()))?;
        }
        AlterAction::RenameEnumValue { ty, old, new } => {
            let ty = *ty;
            rename_stored_enum_label(cx, ty, old, new)?;
        }
        AlterAction::DomainDefault { domain, default } => {
            let domain = *domain;
            let default = default.clone();
            run_plain(cx, |d| d.alter_domain_default(domain, default))?;
        }
        AlterAction::DomainNotNull { domain, set, name } => {
            let domain = *domain;
            let set = *set;
            let (cols, outcome) = run_ddl(cx, |d| d.alter_domain_not_null(domain, set, name.as_deref()))?;
            if set {
                validate_domain_not_null(cx, &cols)?;
            }
            run_followups(cx, &outcome.follow_ups, None, &[])?;
        }
        AlterAction::AddDomainConstraint { domain, spec } => {
            let domain = *domain;
            let ((con, cols), outcome) = run_ddl(cx, |d| d.add_domain_constraint(domain, spec))?;
            if !cols.is_empty() {
                let base = domain_base(cx, domain)?;
                let stored = check_of(cx, con)
                    .ok_or_else(|| PgError::internal(format!("domain constraint {con} has no check expression")))?;
                validate_domain_check(cx, &cols, base, &stored)?;
            }
            run_followups(cx, &outcome.follow_ups, None, &[])?;
        }
        AlterAction::DropDomainConstraint { domain, name, missing_ok, cascade } => {
            let domain = *domain;
            let missing_ok = *missing_ok;
            let behavior = if *cascade { DropBehavior::Cascade } else { DropBehavior::Restrict };
            run_plain(cx, |d| d.drop_domain_constraint(domain, name, missing_ok, behavior).map(|_dropped| ()))?;
        }
        AlterAction::RenameDomainConstraint { domain, old, new } => {
            let domain = *domain;
            run_plain(cx, |d| d.rename_domain_constraint(domain, old, new))?;
        }
        AlterAction::ValidateDomainConstraint { domain, name } => {
            let domain = *domain;
            // The CHECK text is read before the catalog call; validation does not change it.
            let stored = check_by_name(cx, domain, name);
            let (cols, outcome) = run_ddl(cx, |d| d.validate_domain_constraint(domain, name))?;
            if !cols.is_empty() {
                let base = domain_base(cx, domain)?;
                let stored = stored.ok_or_else(|| PgError::internal(format!("domain constraint \"{name}\" has no check expression")))?;
                validate_domain_check(cx, &cols, base, &stored)?;
            }
            run_followups(cx, &outcome.follow_ups, None, &[])?;
        }
        AlterAction::FunctionAttrs { func, changes, config } => {
            let func = *func;
            let mut changes = changes.clone();
            if !config.is_empty() {
                let current = cx.se.env.snapshot().function(func).map(|f| f.config.clone()).unwrap_or_default();
                changes.set_config = crate::ddl_objects::routine_config(cx, current, config)?;
                changes.reset_all = true;
            }
            run_plain(cx, |d| d.alter_function_attrs(func, &changes))?;
            cx.se.services.forget_plpgsql_analyses(func);
        }
        AlterAction::RenameFunction { func, new_name } => {
            let func = *func;
            run_plain(cx, |d| d.rename_function(func, new_name, &rw))?;
            cx.se.services.forget_plpgsql_analyses(func);
        }
        AlterAction::SetFunctionSchema { func, new_schema } => {
            let (func, new_schema) = (*func, *new_schema);
            run_plain(cx, |d| d.set_function_schema(func, new_schema, &rw)).map_err(|e| {
                crate::ddl_objects::reference_lost_wait(cx, &[crate::ddl_objects::Reference::Schema(new_schema)], e)
            })?;
            cx.se.services.forget_plpgsql_analyses(func);
        }
        AlterAction::FunctionExtension { func, extension, remove } => {
            let (func, extension, remove) = (*func, *extension, *remove);
            run_plain(cx, |d| d.function_depends_on_extension(func, extension, remove))?;
        }
        AlterAction::FunctionOwner { func, new_owner } => {
            let (func, new_owner) = (*func, *new_owner);
            run_plain(cx, |d| d.alter_function_owner(func, new_owner))?;
        }
        AlterAction::Role { role, changes } => {
            let role = *role;
            let mut changes = changes.clone();
            let role_name = cx.se.env.snapshot().role_name(role).unwrap_or_default().to_string();
            if let Some(Some(p)) = &mut changes.password {
                *p = crate::role_password::encrypt_password_for(cx, p, &role_name)?;
            }
            run_plain(cx, |d| d.alter_role(role, &changes))?;
        }
        AlterAction::RenameRole { role, new_name } => {
            let role = *role;
            run_plain(cx, |d| d.rename_role(role, new_name))?;
        }
        AlterAction::RoleConfig { role, database, change } => {
            let (role, database) = (*role, database.as_deref());
            run_plain(cx, |d| d.role_setting_database(role, database).map(drop))?;
            let has_settings = {
                let snapshot = cx.se.env.snapshot();
                let db = database.and_then(|n| snapshot.database_by_name(n));
                match (role, db) {
                    (0, Some(db)) => !db.config.is_empty(),
                    (_, None) if role != 0 => snapshot.role(role).is_some_and(|r| !r.config.is_empty()),
                    _ => {
                        let db = db.map_or(0, |d| d.oid);
                        snapshot.role_settings().any(|s| s.role == role && s.database == db && !s.config.is_empty())
                    }
                }
            };
            let (guc, value) = stored_setting(cx, change, has_settings)?;
            let settings = cx.se.guc;
            run_plain(cx, |d| {
                d.alter_role_setting(role, database, guc.as_deref(), value.as_deref(), |setting| {
                    settings.check_reset(setting).is_ok()
                })
            })?;
        }
        AlterAction::RenameDatabase { name, new_name } => {
            let database = cx.se.env.snapshot().database_by_name(name).map(|d| d.oid);
            run_plain(cx, |d| d.rename_database(name, new_name))?;
            // PG `RenameDatabase`: last, when the command is known to be allowed.
            if let Some(database) = database {
                cx.txn.require_unused_database(database, name)?;
            }
        }
        AlterAction::DatabaseOwner { name, new_owner } => {
            let new_owner = *new_owner;
            run_plain(cx, |d| d.alter_database_owner(name, new_owner))?;
        }
        AlterAction::DatabaseConfig { name, change } => {
            run_plain(cx, |d| d.database_config_target(name, "ALTER DATABASE SET").map(drop))?;
            let has_settings = cx.se.env.snapshot().database_by_name(name).is_some_and(|d| !d.config.is_empty());
            let settings = cx.se.guc;
            match stored_setting(cx, change, has_settings)? {
                (Some(guc), value) => run_plain(cx, |d| d.set_database_config(name, &guc, value.as_deref()))?,
                (None, _) => {
                    run_plain(cx, |d| d.reset_database_config_all(name, |setting| settings.check_reset(setting).is_ok()))?
                }
            }
        }
        AlterAction::DatabaseRefreshCollation { name } => {
            run_plain(cx, |d| d.refresh_database_collation(name))?;
        }
        AlterAction::DatabaseTablespace { name, tablespace } => {
            crate::tablespace::move_database(cx, name, tablespace)?;
        }
        AlterAction::RenameTablespace { name, new_name } => run_plain(cx, |d| d.rename_tablespace(name, new_name))?,
        AlterAction::TablespaceOptions { name, set, reset } => {
            run_plain(cx, |d| d.alter_tablespace_options(name, set, reset))?;
        }
        AlterAction::MoveAllInTablespace(m) => crate::tablespace::move_all(cx, m)?,
        AlterAction::DatabaseOptions { name, allow_conn, conn_limit, is_template } => {
            let (allow_conn, conn_limit, is_template) = (*allow_conn, *conn_limit, *is_template);
            run_plain(cx, |d| d.alter_database_options(name, allow_conn, conn_limit, is_template))?;
        }
        AlterAction::Owner { addr, new_owner } => {
            let new_owner = *new_owner;
            run_plain(cx, |d| d.alter_owner(addr, new_owner))?;
        }
    }
    Ok(ExecResult::command(action.tag()))
}

/// The parameter a stored `SET` / `RESET` names (None = all of them) and its new value (None = removed). PG
/// `AlterSetting` checks the name of a `RESET` only when there are settings to remove it from.
fn stored_setting(cx: &ExecContext, change: &ConfigChange, has_settings: bool) -> Result<(Option<String>, Option<String>)> {
    let name = match change {
        ConfigChange::ResetAll => {
            // Anyone but a superuser removes only the settings this role may set.
            cx.se.guc.set_parameter_rights(ParameterRights::of(&cx.se.env)?);
            return Ok((None, None));
        }
        ConfigChange::Reset { name } => {
            if has_settings {
                cx.se.guc.set_parameter_rights(ParameterRights::of(&cx.se.env)?);
                cx.se.guc.check_reset(name)?;
            }
            return Ok((Some(name.clone()), None));
        }
        ConfigChange::Set { name, .. } | ConfigChange::FromCurrent { name } => name,
    };
    let entry = routine_config(cx, Vec::new(), std::slice::from_ref(change))?.pop().unwrap_or_default();
    let (name, value) = entry.split_once('=').unwrap_or((name, ""));
    cx.se.guc.define_placeholder(name)?;
    Ok((Some(name.to_string()), Some(value.to_string())))
}

/// One catalog statement that returns nothing, followed by its data-level follow-ups.
fn run_plain<F>(cx: &mut ExecContext, f: F) -> Result<()>
where
    F: FnOnce(&mut CatalogTxn) -> Result<()>,
{
    let ((), outcome) = run_ddl(cx, f)?;
    run_followups(cx, &outcome.follow_ups, None, &[])
}

// ---------------------------------------------------------------------------------------------
// Errors (oracle-verified wording; the shared `error` constructors use "of relation" instead)
// ---------------------------------------------------------------------------------------------

/// 23502 raised by `ALTER DOMAIN ... SET NOT NULL` over an existing NULL.
fn not_null_error(schema: &str, table: &str, column: &str) -> PgError {
    PgError::new(SqlState::NOT_NULL_VIOLATION, format!("column \"{column}\" of table \"{table}\" contains null values"))
        .with_table(schema, table)
        .with_column(column)
}

/// 23514 raised by `ALTER DOMAIN ... ADD CONSTRAINT` / `VALIDATE CONSTRAINT` over a violating value.
fn domain_check_error(schema: &str, table: &str, column: &str) -> PgError {
    PgError::new(
        SqlState::CHECK_VIOLATION,
        format!("column \"{column}\" of table \"{table}\" contains values that violate the new constraint"),
    )
    .with_table(schema, table)
    .with_column(column)
}

// ---------------------------------------------------------------------------------------------
// Catalog lookups
// ---------------------------------------------------------------------------------------------

/// Stored CHECK of constraint `con` (after the catalog call, so the new constraint is visible).
fn check_of(cx: &ExecContext, con: Oid) -> Option<StoredExpr> {
    cx.se.env.snapshot().constraint(con).and_then(|c| c.check.clone())
}

/// Stored CHECK of the domain constraint named `name` on `domain`.
fn check_by_name(cx: &ExecContext, domain: Oid, name: &str) -> Option<StoredExpr> {
    cx.se
        .env
        .snapshot()
        .domain_constraints(domain)
        .into_iter()
        .find(|c| c.name.as_str() == name)
        .and_then(|c| c.check.clone())
}

/// Base type of domain `domain` (the type of `VALUE`).
fn domain_base(cx: &ExecContext, domain: Oid) -> Result<TypeId> {
    match cx.se.env.snapshot().type_obj(domain) {
        Some(t) => match &t.def {
            TypeDef::Domain { base, .. } => Ok(*base),
            _ => Err(PgError::internal(format!("type {domain} is not a domain"))),
        },
        None => Err(PgError::internal(format!("cache lookup failed for type {domain}"))),
    }
}

/// Column name of `attnum` in `td`.
fn column_name(td: &TableDesc, attnum: i16) -> Result<String> {
    match td.col(attnum) {
        Some(c) => Ok(c.name.clone()),
        None => Err(PgError::internal(format!("attribute {attnum} of relation {} not found", td.oid))),
    }
}

/// Index of attnum `attnum` in a completed row (attribute slots are 1-based).
fn slot_index(attnum: i16) -> Result<usize> {
    usize::try_from(i32::from(attnum) - 1).map_err(|_| PgError::internal(format!("invalid attribute number {attnum}")))
}

/// Whether the value in `slot` is NULL. A slot beyond the row is NULL (`TableDesc::complete_row` pads rows).
fn is_null_at(row: &[Datum], slot: usize) -> bool {
    match row.get(slot) {
        Some(d) => d.is_null(),
        None => true,
    }
}

/// Bind the CHECK text of a domain whose value has type `value_type` (module docs). The result is
/// executable over the one-slot row `[value]`.
fn bind_domain_check(cx: &ExecContext, value_type: TypeId, stored: &StoredExpr) -> Result<BoundExpr> {
    let sql = stored.sql.as_str();
    let env = cx.se.stored_text_env();
    let _names = env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = env.enter_stored_casts(&stored);
    let bctx = BindContext {
        env: &env,
        session: BindSession { database: cx.se.services.database_name() },
        io_config: cx.se.io.clone(),
        statement_timestamp: cx.se.statement_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&bctx, &src);
    table_expr_scope(&mut b, "domain", &[("value".to_string(), value_type)])?;
    let parsed = parse_expr_text(sql)?;
    let bound = bind_expr(&mut b, &parsed, ExprCtx::check())?;
    columns_to_input_refs(bound)
}

// ---------------------------------------------------------------------------------------------
/// A partition bound holds its values as text too. `env` is the catalog from before the rename, `cx` has the one after.
fn rename_in_partition_bounds(cx: &mut ExecContext, env: &CatalogEnv, enum_oid: Oid, old: &str, new: &str) -> Result<()> {
    let snapshot = env.snapshot();
    let mut renamed: Vec<(Oid, String)> = Vec::new();
    for relation in snapshot.data().relations.values() {
        let Some((parent, text)) = &relation.partition_of else { continue };
        let Some(parent) = snapshot.relation(*parent) else { continue };
        let types = partition::key_types(parent);
        if !types.iter().any(|t| type_reaches_enum(env, t.oid, enum_oid)) {
            continue;
        }
        let config = partition::io_config();
        let (before, after) = (IoCtx::new(env, &config), IoCtx::new(&cx.se.env, &config));
        let mut bound = PartitionBound::parse(text)?;
        let changed = bound.change_values(|i, value| {
            let Some(&ty) = types.get(i).filter(|t| type_reaches_enum(env, t.oid, enum_oid)) else { return Ok(None) };
            let mut datum = io::input(&before, ty, value)?;
            if !enum_type::rename_stored_label(env, ty.oid, enum_oid, old, new, &mut datum)? {
                return Ok(None);
            }
            io::output(&after, ty, &datum).map(Some)
        })?;
        if changed {
            renamed.push((relation.oid, bound.to_sql(&types)));
        }
    }
    if renamed.is_empty() {
        return Ok(());
    }
    run_plain(cx, |ddl| {
        for (oid, text) in renamed {
            ddl.update_relation(oid, |relation| {
                if let Some((_, bound)) = &mut relation.partition_of {
                    *bound = text;
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}

fn rename_enum_scalar_default(
    sql: &str,
    enum_name: &str,
    old: &str,
    new: &str,
) -> Result<Option<String>> {
    use sqlparser::ast::{DataType, Expr, Value};

    fn strip_nested(mut expr: &mut Expr) -> &mut Expr {
        loop {
            match expr {
                Expr::Nested(inner) => expr = inner,
                _ => return expr,
            }
        }
    }
    fn literal(expr: &mut Expr, old: &str, new: &str) -> bool {
        match expr {
            Expr::Value(value) if matches!(&value.value, Value::SingleQuotedString(s) if s == old) =>
            {
                value.value = Value::SingleQuotedString(new.to_owned());
                true
            }
            _ => false,
        }
    }

    let mut expr = parse_expr_text(sql)?;
    let mut changed = false;
    let _ = sqlparser::ast::visit_expressions_mut(&mut expr, |node| {
        if let Expr::Cast {
            expr,
            data_type: DataType::Custom(name, _),
            ..
        } = node {
            let matches = name.0.last().and_then(|part| part.as_ident()).is_some_and(|part| {
                if part.quote_style.is_some() {
                    part.value == enum_name
                } else {
                    part.value.eq_ignore_ascii_case(enum_name)
                }
            });
            if matches {
                changed |= literal(strip_nested(expr), old, new);
            }
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
    Ok(changed.then(|| expr.to_string()))
}

// ALTER TYPE ... RENAME VALUE over stored rows
// ---------------------------------------------------------------------------------------------

/// Visit each reachable type once, including domains, arrays and composite fields.
fn type_reaches_enum(env: &dyn TypeEnv, ty: Oid, enum_oid: Oid) -> bool {
    let mut pending = vec![ty];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(current) = pending.pop() {
        if current == enum_oid {
            return true;
        }
        if current == 0 || !seen.insert(current) {
            continue;
        }
        if let Some(info) = env.type_info(current) {
            if info.typtype == b'd' {
                pending.push(info.basetype);
            }
            if info.elem != 0 {
                pending.push(info.elem);
            }
        }
        if let Some(fields) = env.composite_fields(current) {
            pending.extend(fields.iter().filter(|f| !f.dropped).map(|f| f.type_id.oid));
        }
    }
    false
}

/// `RENAME VALUE` data step. Stored enum values are label text (`pgarbor_types::enum_type` module
/// docs), unlike PG's pg_enum OIDs, so rows written before the rename would keep a label that no
/// longer exists and fail on output with 22P03. Rewrite every stored `old` of the enum to `new` in
/// each table column whose type reaches the enum, then rebuild the indexes of every changed table.
/// No constraint is re-checked: PG never revisits rows on a rename.
fn rename_stored_enum_label(cx: &mut ExecContext, enum_oid: Oid, old: &str, new: &str) -> Result<()> {
    let env = cx.se.env.clone();
    let mut tables: Vec<(Oid, Vec<(usize, Oid)>)> = env
        .snapshot()
        .data()
        .relations
        .values()
        .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
        .map(|r| {
            let slots: Vec<(usize, Oid)> = r
                .columns
                .iter()
                .filter(|c| !c.dropped && c.attnum >= 1 && type_reaches_enum(&env, c.type_id.oid, enum_oid))
                .map(|c| ((c.attnum - 1) as usize, c.type_id.oid))
                .collect();
            (r.oid, slots)
        })
        .filter(|(_, slots)| !slots.is_empty())
        .collect();

    // Keep the dependency set stable through the rewrite. Waiting for a writer
    // could leave this statement scanning a snapshot from before its commit.
    tables.sort_unstable_by_key(|(oid, _)| *oid);
    for (oid, _) in &tables {
        use pgarbor_core::{locks::LockMode, WaitPolicy};
        if !cx.txn.lock_relation(*oid, LockMode::ShareRowExclusive, WaitPolicy::Block)? {
            return Err(crate::error::relation_lock_not_available(&oid.to_string()));
        }
    }
    cx.txn.ensure_rewrite_snapshot(&tables.iter().map(|(oid, _)| *oid).collect::<Vec<_>>())?;
    run_plain(cx, |d| d.rename_enum_value(enum_oid, old, new))?;

    // Defaults and fast ADD COLUMN values are stored separately from row tuples. Keep their
    // typed scalar enum constants in sync too, so later INSERT DEFAULT VALUES and old short
    // tuples remain valid after the catalog label is renamed.
    let enum_name = env
        .type_info(enum_oid)
        .map(|info| info.name.to_string())
        .unwrap_or_default();
    let mut changed_relations = Vec::new();
    let snapshot = env.snapshot();
    for relation in snapshot.data().relations.values() {
        if !relation.columns.iter().any(|c| !c.dropped && c.type_id.oid == enum_oid) {
            continue;
        }
        let mut updated = relation.clone();
        let mut changed = false;
        for (column, next) in relation.columns.iter().zip(updated.columns.iter_mut()) {
            if column.dropped || column.type_id.oid != enum_oid {
                continue;
            }
            if let Some(default) = &mut next.default {
                if let Some(sql) =
                    rename_enum_scalar_default(&default.expr.sql, &enum_name, old, new)?
                {
                    default.expr.sql = sql;
                    changed = true;
                }
            }
            // missing_value is already the type's output representation, and only belongs to
            // this typed column. Compare the complete value, never substrings.
            if column.missing_value.as_deref() == Some(old) {
                next.missing_value = Some(new.to_owned());
                changed = true;
            }
        }
        if changed {
            changed_relations.push((relation.oid, updated));
        }
    }
    if !changed_relations.is_empty() {
        run_plain(cx, |ddl| {
            for (oid, updated) in changed_relations {
                ddl.update_relation(oid, |relation| {
                    *relation = updated;
                    Ok(())
                })?;
            }
            Ok(())
        })?;
    }

    rename_in_partition_bounds(cx, &env, enum_oid, old, new)?;

    for (table, slots) in tables {
        let td = build_table_desc(&cx.se, table)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        let mut cursor = HeapCursor::new(table);
        let mut counter: u32 = 0;
        let mut changed_any = false;
        while let Some((rowid, version, mut row)) = cursor.next_version(&mut ex, &td, None)? {
            ex.tick(&mut counter)?;
            let mut changed = false;
            for &(slot, col_ty) in &slots {
                if let Some(v) = row.get_mut(slot) {
                    changed |= enum_type::rename_stored_label(&env, col_ty, enum_oid, old, new, v)?;
                }
            }
            if changed {
                rowstore::store_version(&mut ex, &td, rowid, &version, &row)?;
                changed_any = true;
            }
        }
        if changed_any {
            index_maint::rebuild_unchecked(&mut ex, &td)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Validation scans (PG `validateDomainNotNullConstraint` / `validateDomainCheckConstraint`)
// ---------------------------------------------------------------------------------------------

/// The rows of `td` as committed now, and the transaction's own, whatever its isolation level (PG scans with
/// `GetLatestSnapshot`).
fn each_latest_row(
    ex: &mut Executor,
    td: &TableDesc,
    mut check: impl FnMut(&mut Executor, &[Datum]) -> Result<()>,
) -> Result<()> {
    let prior = ex.txn().begin_latest_read()?;
    let mut read = || {
        let mut cursor = HeapCursor::new(td.oid);
        let mut counter = 0;
        while let Some((_rowid, row)) = cursor.next(ex, td, None)? {
            ex.tick(&mut counter)?;
            check(ex, &row)?;
        }
        Ok(())
    };
    let out = read();
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    out
}

/// SET NOT NULL over existing rows: the first NULL in any listed column fails with 23502.
fn validate_domain_not_null(cx: &mut ExecContext, cols: &[(Oid, i16)]) -> Result<()> {
    for &(table, attnum) in cols {
        let td = table_desc(cx, table)?;
        let column = column_name(&td, attnum)?;
        let slot = slot_index(attnum)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        each_latest_row(&mut ex, &td, |_, row| match is_null_at(row, slot) {
            true => Err(not_null_error(&td.schema, &td.name, &column)),
            false => Ok(()),
        })?;
    }
    Ok(())
}

/// Validate a domain CHECK over existing values: a NULL passes, a FALSE fails with 23514, TRUE passes.
fn validate_domain_check(cx: &mut ExecContext, cols: &[(Oid, i16)], value_type: TypeId, stored: &StoredExpr) -> Result<()> {
    if cols.is_empty() {
        return Ok(());
    }
    let check = bind_domain_check(cx, value_type, stored)?;
    for &(table, attnum) in cols {
        let td = table_desc(cx, table)?;
        let column = column_name(&td, attnum)?;
        let slot = slot_index(attnum)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        each_latest_row(&mut ex, &td, |ex, row| {
            if is_null_at(row, slot) {
                return Ok(());
            }
            let value = row[slot].clone();
            match eval::eval(ex, &check, &[value])? {
                Datum::Bool(false) => Err(domain_check_error(&td.schema, &td.name, &column)),
                _ => Ok(()),
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_index_tag_is_alter_index() {
        let a = AlterAction::RenameRelation {
            rel: 16400,
            new_name: "i2".to_string(),
            keyword: AlterRelKeyword::Index,
        };
        assert_eq!(a.tag(), "ALTER INDEX");
        let s = AlterAction::RenameSchema { old: "a".to_string(), new: "b".to_string() };
        assert_eq!(s.tag(), "ALTER SCHEMA");
    }

    #[test]
    fn domain_error_messages_match_oracle() {
        let n = not_null_error("public", "t", "a");
        assert_eq!(n.sqlstate, SqlState::NOT_NULL_VIOLATION);
        assert_eq!(n.message, "column \"a\" of table \"t\" contains null values");
        assert_eq!(n.table.as_deref(), Some("t"));
        assert_eq!(n.column.as_deref(), Some("a"));

        let c = domain_check_error("public", "t", "a");
        assert_eq!(c.sqlstate, SqlState::CHECK_VIOLATION);
        assert_eq!(c.message, "column \"a\" of table \"t\" contains values that violate the new constraint");
    }

    #[test]
    fn attnum_to_slot_and_null_padding() {
        assert!(slot_index(0).is_err());
        assert_eq!(slot_index(1).ok(), Some(0));
        assert_eq!(slot_index(3).ok(), Some(2));
        let row = vec![Datum::Int4(1), Datum::Null];
        assert!(!is_null_at(&row, 0));
        assert!(is_null_at(&row, 1));
        assert!(is_null_at(&row, 5));
    }
}
