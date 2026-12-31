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
//!   `ALTER TYPE ... ADD VALUE` inside a transaction block is allowed in PG >= 12 (the new label cannot be
//!   used until commit; not enforced in v1).
//!
//! Domain validation (PG 18.6 `commands/typecmds.c`, `validateDomainNotNullConstraint` and
//! `validateDomainCheckConstraint`): NULL column values are skipped by CHECK validation (a NULL passes a
//! CHECK), and a NOT NULL validation fails on the first NULL. The scans read the transaction view through
//! `rowstore::HeapCursor` and evaluate the CHECK expression with `eval::eval` on the same executor.
//! The CHECK text refers to the domain value as `VALUE`; it is bound once per statement over a synthetic
//! one-column scope named `value` of the domain's base type (`tabledesc::columns_to_input_refs` turns it
//! into `InputRef(0)`), mirroring the binding recipe of `eval_cast` (module docs there).
use pgarbor_catalog::ddl::typedef::{domain_check_locks, DomainCheck};
use pgarbor_catalog::{CatalogTxn, DropBehavior};
use pgarbor_common::{PgError, Result};
#[cfg(test)]
use pgarbor_common::SqlState;
use pgarbor_sql::ir::{AlterAction, AlterRelKeyword, ConfigChange};
use pgarbor_sql::rewrite::SqlExprRewriter;
#[cfg(test)]
use pgarbor_types::Datum;

use crate::context::{ExecContext, ParameterRights};
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::ddl_objects::routine_config;
use crate::result::ExecResult;

#[path = "ddl_alter_domain.rs"]
mod domain;
use domain::{check_by_name, check_of, domain_base, rename_stored_enum_label, validate_domain_check, validate_domain_not_null};
#[cfg(test)]
use domain::{domain_check_error, is_null_at, not_null_error, slot_index};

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
pub(super) fn run_plain<F>(cx: &mut ExecContext, f: F) -> Result<()>
where
    F: FnOnce(&mut CatalogTxn) -> Result<()>,
{
    let ((), outcome) = run_ddl(cx, f)?;
    run_followups(cx, &outcome.follow_ups, None, &[])
}

#[cfg(test)]
#[path = "ddl_alter_tests.rs"]
mod tests;
