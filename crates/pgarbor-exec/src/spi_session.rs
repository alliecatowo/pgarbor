//! Session-level statements and GUC/role helpers executed inside SPI (`SET`, `RESET`, `SHOW`,
//! `SET ROLE`, `PREPARE`, `DEALLOCATE`, `NOTIFY`, and utility command guards).

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_sql::ir::{BoundStatement, DiscardKind, SetValue, TransactionStmt};
use pgarbor_types::{Datum, TypeId};

use crate::context::{ExecContext, ParameterRights};

use super::{sync_masking_role, unsupported_transaction_command, SpiResult};

/// A setting assigned from inside a statement (`set_config`, `SET` in a function, a function's `SET`
/// clause), with its new value. `role` needs the checks `SET ROLE` makes (PG `check_role`), so it
/// never goes to the setting store unchecked.
pub fn set_setting(cx: &mut ExecContext, name: &str, value: &str, local: bool) -> Result<String> {
    if name.eq_ignore_ascii_case("session_authorization") {
        set_session_authorization(cx, value, local)?;
        return Ok(value.to_string());
    }
    if name.eq_ignore_ascii_case("default_text_search_config") {
        let value = cx.se.env.ts_config_setting(value)?;
        cx.se.guc.set_resolved(name, &value, local)?;
        return Ok(value);
    }
    if name.eq_ignore_ascii_case("default_table_access_method") {
        cx.se.env.check_default_table_access_method(value)?;
    }
    if name.eq_ignore_ascii_case("temp_tablespaces") {
        cx.se.env.check_temp_tablespace_list(value)?;
    }
    if !name.eq_ignore_ascii_case("role") {
        let rights = ParameterRights::of(&cx.se.env)?;
        cx.se.guc.set_parameter_rights(rights);
        cx.se.env.snapshot().check_setting_object(name, value)?;
        let new_value = cx.se.guc.set(name, value, local)?;
        refresh_search_path(cx, name)?;
        return Ok(new_value);
    }
    reject_restricted_identity_change(cx, "role")?;
    let session_user = cx.se.env.session_user();
    let user = if value == "none" {
        session_user
    } else {
        let Some(role) = cx.se.env.snapshot().role_by_name(value) else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("role \"{value}\" does not exist")));
        };
        let oid = role.oid;
        if !RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?.can_set_role(session_user, oid)? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to set role \"{value}\"")));
        }
        oid
    };
    switch_role(cx, value, user, local)?;
    Ok(value.to_string())
}

/// `RESET name` / `SET name TO DEFAULT` in a function.
pub(crate) fn reset_setting(cx: &mut ExecContext, name: &str, local: bool) -> Result<String> {
    if name.eq_ignore_ascii_case("role") {
        reset_role(cx, local)?;
    } else if name.eq_ignore_ascii_case("session_authorization") {
        reset_session_authorization(cx, local)?;
    } else {
        let rights = ParameterRights::of(&cx.se.env)?;
        cx.se.guc.set_parameter_rights(rights);
        cx.se.guc.reset_to_default(name, local)?;
        refresh_search_path(cx, name)?;
    }
    Ok(cx.se.guc.get(name).unwrap_or_default())
}

/// Put back the value a function's `SET` clause replaced. The value was in force before, so the current user
/// needs no right to set it.
pub(crate) fn restore_setting(cx: &mut ExecContext, name: &str, value: &str) -> Result<()> {
    cx.se.guc.set_parameter_rights(ParameterRights { superuser: true, granted: Vec::new() });
    let restored = if name.eq_ignore_ascii_case("default_text_search_config") {
        cx.se.guc.set_resolved(name, value, true)
    } else {
        cx.se.guc.set(name, value, true).map(|_| ())
    };
    cx.se.guc.set_parameter_rights(ParameterRights::default());
    restored?;
    refresh_search_path(cx, name)
}

/// PG `set_config_option` for `role` and `session_authorization`: neither may change while the
/// current user is one a function or a maintenance command imposed.
fn reject_restricted_identity_change(cx: &ExecContext, name: &str) -> Result<()> {
    let context = if cx.stmt.security_restricted {
        "security-restricted operation"
    } else if cx.stmt.security_definer_depth > 0 {
        "security-definer function"
    } else {
        return Ok(());
    };
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("cannot set parameter \"{name}\" within {context}"),
    ))
}

/// PG `CheckRestrictedOperation`: a command that touches session state is refused in a security-restricted
/// operation (a maintenance command or a materialized view refresh run for another owner).
pub(crate) fn restricted_operation(cx: &ExecContext, command: &str) -> Result<()> {
    if cx.stmt.security_restricted {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("cannot execute {command} within security-restricted operation"),
        ));
    }
    Ok(())
}

/// `RESET ROLE`: back to the role of the login (a stored or startup `role` setting), which was authorized then.
fn reset_role(cx: &mut ExecContext, local: bool) -> Result<()> {
    reject_restricted_identity_change(cx, "role")?;
    let value = cx.se.guc.reset_value("role").unwrap_or_else(|| "none".to_string());
    // The login recorded the role's OID, which still names it after a rename.
    let user = if value == "none" {
        0
    } else {
        cx.se
            .guc
            .connection_value("role_oid")
            .and_then(|v| v.parse::<Oid>().ok())
            .filter(|&oid| oid != 0)
            .ok_or_else(|| PgError::internal("session settings have no valid role_oid"))?
    };
    switch_role(cx, &value, user, local)
}

/// Act as `user`, with `value` as the `role` setting. The caller has authorized it.
pub(crate) fn switch_role(cx: &mut ExecContext, value: &str, user: Oid, local: bool) -> Result<()> {
    let session_user = cx.se.env.session_user();
    let user = if value == "none" { session_user } else { user };
    let is_superuser = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?.is_superuser(user);
    let role_oid = if value == "none" { 0 } else { user };
    let path = match cx.se.guc.get("search_path") {
        Some(p) => pgarbor_catalog::search_path::SearchPath::parse(&p)?,
        None => return Err(PgError::internal("session settings have no search_path")),
    };
    cx.se.guc.set_role(value, role_oid, is_superuser, local)?;
    // The rest of this statement already runs as that user.
    cx.se.env = cx.se.env.with_current_user(user, &path)?;
    sync_masking_role(cx);
    Ok(())
}

/// `SET [LOCAL] SESSION AUTHORIZATION name` / `set_config('session_authorization', ...)`: the
/// authenticated login user must be a superuser or match `name`.
fn set_session_authorization(cx: &mut ExecContext, name: &str, local: bool) -> Result<()> {
    reject_restricted_identity_change(cx, "session_authorization")?;
    let authenticated = cx
        .se
        .guc
        .connection_value("session_authorization_oid")
        .and_then(|v| v.parse::<Oid>().ok())
        .ok_or_else(|| PgError::internal("session settings have no session_authorization_oid"))?;
    let Some(role) = cx.se.env.snapshot().role_by_name(name) else {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("role \"{name}\" does not exist")));
    };
    let oid = role.oid;
    let graph = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?;
    if oid != authenticated && !graph.is_superuser(authenticated) {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to set session authorization \"{name}\""),
        ));
    }
    switch_session_authorization(cx, name, oid, "none", 0, local)
}

/// `RESET SESSION AUTHORIZATION`: back to the authenticated login user and startup `role`.
fn reset_session_authorization(cx: &mut ExecContext, local: bool) -> Result<()> {
    reject_restricted_identity_change(cx, "session_authorization")?;
    let authenticated = cx
        .se
        .guc
        .connection_value("session_authorization_oid")
        .and_then(|v| v.parse::<Oid>().ok())
        .ok_or_else(|| PgError::internal("session settings have no session_authorization_oid"))?;
    let auth_name = cx
        .se
        .guc
        .connection_value("session_authorization")
        .or_else(|| cx.se.env.snapshot().role(authenticated).map(|r| r.name.clone()))
        .unwrap_or_else(|| "postgres".to_string());
    let role_name = cx.se.guc.reset_value("role").unwrap_or_else(|| "none".to_string());
    let role_oid = if role_name == "none" {
        0
    } else {
        cx.se
            .guc
            .connection_value("role_oid")
            .and_then(|v| v.parse::<Oid>().ok())
            .filter(|&oid| oid != 0)
            .ok_or_else(|| PgError::internal("session settings have no valid role_oid"))?
    };
    switch_session_authorization(cx, &auth_name, authenticated, &role_name, role_oid, local)
}

fn switch_session_authorization(
    cx: &mut ExecContext,
    session_name: &str,
    session_oid: Oid,
    role_name: &str,
    role_oid: Oid,
    local: bool,
) -> Result<()> {
    let current = if role_oid == 0 { session_oid } else { role_oid };
    let is_superuser = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?.is_superuser(current);
    let path = match cx.se.guc.get("search_path") {
        Some(p) => pgarbor_catalog::search_path::SearchPath::parse(&p)?,
        None => return Err(PgError::internal("session settings have no search_path")),
    };
    cx.se.guc.set_session_authorization(session_name, session_oid, role_name, role_oid, is_superuser, local)?;
    cx.se.env = cx.se.env.clone().with_session(session_oid, cx.se.env.database()).with_current_user(current, &path)?;
    sync_masking_role(cx);
    cx.stmt.tables.borrow_mut().clear();
    Ok(())
}

/// SET / RESET / SHOW run against the GUC table; other session statements are 0A000.
pub(super) fn session_statement(cx: &mut ExecContext, stmt: &BoundStatement) -> Result<Option<SpiResult>> {
    use BoundStatement as S;
    if let BoundStatement::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::Reindex, targets, .. } = stmt {
        crate::utility::check_partitioned_reindex(cx.se.env.snapshot(), targets, |command| {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, format!("{command} cannot be executed from a function")))
        })?;
    }
    match stmt {
        S::Set(s) => {
            let local = matches!(s.scope, pgarbor_sql::ir::SetScope::Local);
            match &s.value {
                SetValue::Values(v) => {
                    set_setting(cx, &s.name, &v.join(", "), local)?;
                }
                SetValue::Default => {
                    reset_setting(cx, &s.name, local)?;
                }
                SetValue::FromCurrent => {
                    if s.name.eq_ignore_ascii_case("role") || s.name.eq_ignore_ascii_case("session_authorization") {
                        reject_restricted_identity_change(cx, &s.name.to_ascii_lowercase())?;
                    }
                }
            }
            Ok(Some(SpiResult { tag: "SET".into(), ..SpiResult::default() }))
        }
        S::SetRole { role, local } => {
            set_setting(cx, "role", role.as_deref().unwrap_or("none"), *local)?;
            let tag = stmt.tag();
            Ok(Some(SpiResult { tag, ..SpiResult::default() }))
        }
        S::Show(Some(name)) => {
            let value = cx.se.guc.get(name).ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_OBJECT, format!("unrecognized configuration parameter \"{name}\""))
            })?;
            Ok(Some(SpiResult {
                columns: vec![ColumnDesc { name: name.clone(), type_id: TypeId::TEXT, table_oid: 0, column_attnum: 0 }],
                rows: vec![vec![Datum::Text(value)]],
                tag: "SHOW".into(),
                processed: 1,
                returns_rows: true,
            }))
        }
        // PostgreSQL parses this one as `SET`, so procedural code may run it.
        S::Transaction(TransactionStmt::SetTransaction(modes)) => {
            cx.txn.set_transaction_modes(modes, cx.stmt.snapshot_unused)?;
            Ok(Some(SpiResult { tag: "SET".into(), ..SpiResult::default() }))
        }
        S::Transaction(_) => Err(unsupported_transaction_command()),
        // PreventInTransactionBlock(isTopLevel = false): 25001 `X cannot be executed from a function`.
        S::Vacuum(v) if v.vacuum => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "VACUUM cannot be executed from a function"))
        }
        S::CreateIndex(spec) if spec.concurrently => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE INDEX CONCURRENTLY cannot be executed from a function"))
        }
        S::AlterTable(alter) if alter.commands.iter().any(|c| matches!(c,
            pgarbor_sql::ir::AlterTableCmd::DetachPartition { mode: pgarbor_sql::ir::DetachMode::Concurrently, .. })) =>
        {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "ALTER TABLE ... DETACH CONCURRENTLY cannot be executed from a function"))
        }
        S::Ext(ext) if crate::ddl_ext::subscription_outside_block(&cx.se.env, ext).is_some() => {
            let command = crate::ddl_ext::subscription_outside_block(&cx.se.env, ext).unwrap_or_default();
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, format!("{command} cannot be executed from a function")))
        }
        S::CreateDatabase(_) => Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE DATABASE cannot be executed from a function")),
        S::DropDatabase { .. } => Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "DROP DATABASE cannot be executed from a function")),
        S::CreateTablespace(_) => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE TABLESPACE cannot be executed from a function"))
        }
        S::DropTablespace { .. } => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "DROP TABLESPACE cannot be executed from a function"))
        }
        S::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::ReindexMultiple(command), .. } => Err(PgError::new(
            SqlState::ACTIVE_SQL_TRANSACTION,
            format!("{command} cannot be executed from a function"),
        )),
        S::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::ReindexConcurrently { .. }, .. } => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "REINDEX CONCURRENTLY cannot be executed from a function"))
        }
        S::SetSessionAuthorization { user, local } => {
            match user.as_deref() {
                Some(name) => set_session_authorization(cx, name, *local)?,
                None => reset_session_authorization(cx, *local)?,
            }
            Ok(Some(SpiResult { tag: "SET".into(), ..SpiResult::default() }))
        }
        S::Reset(Some(name)) => {
            reset_setting(cx, name, false)?;
            Ok(Some(SpiResult { tag: "RESET".into(), ..SpiResult::default() }))
        }
        S::Reset(None) => {
            let rights = ParameterRights::of(&cx.se.env)?;
            cx.se.guc.set_parameter_rights(rights);
            cx.se.guc.reset_all()?;
            refresh_search_path(cx, "search_path")?;
            refresh_search_path(cx, "row_security")?;
            refresh_search_path(cx, "session_replication_role")?;
            Ok(Some(SpiResult { tag: "RESET".into(), ..SpiResult::default() }))
        }
        S::Show(None) => {
            let all = cx.se.guc.show_all()?;
            let is_su = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?
                .is_superuser(cx.se.env.current_user());
            let on_off = |v: bool| if v { "on" } else { "off" }.to_string();
            let rows: Vec<Vec<Datum>> = all
                .into_iter()
                .map(|(pname, setting, description)| {
                    let value = match pname.to_ascii_lowercase().as_str() {
                        "transaction_isolation" => cx.txn.isolation().as_pg_str().to_string(),
                        "transaction_read_only" => on_off(cx.txn.is_read_only()),
                        "transaction_deferrable" => match cx.txn.transaction_deferrable() {
                            Some(flag) => on_off(flag),
                            None => setting,
                        },
                        "is_superuser" => on_off(is_su),
                        _ => setting,
                    };
                    vec![Datum::Text(pname), Datum::Text(value), Datum::Text(description)]
                })
                .collect();
            let text_col = |name: &str| ColumnDesc {
                name: name.to_string(),
                type_id: TypeId::TEXT,
                table_oid: 0,
                column_attnum: 0,
            };
            let processed = rows.len() as u64;
            Ok(Some(SpiResult {
                columns: vec![text_col("name"), text_col("setting"), text_col("description")],
                rows,
                tag: "SHOW".into(),
                processed,
                returns_rows: true,
            }))
        }
        S::Load(file) => {
            restricted_operation(cx, "LOAD")?;
            let is_su = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?
                .is_superuser(cx.se.env.current_user());
            let warnings = cx.se.services.load_library(cx.se.guc, file, is_su)?;
            for warning in warnings {
                cx.notice(warning);
            }
            Ok(Some(SpiResult { tag: "LOAD".into(), ..SpiResult::default() }))
        }
        S::Discard(kind) => {
            restricted_operation(cx, "DISCARD")?;
            match kind {
                DiscardKind::All => {
                    return Err(PgError::new(
                        SqlState::ACTIVE_SQL_TRANSACTION,
                        "DISCARD ALL cannot be executed from a function",
                    ));
                }
                DiscardKind::Plans => cx.se.services.discard_plans()?,
                DiscardKind::Sequences => cx.se.services.discard_sequences()?,
                DiscardKind::Temp => crate::temp::discard_temp_objects(cx)?,
            }
            Ok(Some(SpiResult { tag: stmt.tag(), ..SpiResult::default() }))
        }
        S::Listen(channel) => {
            restricted_operation(cx, "LISTEN")?;
            cx.se.services.listen(channel)?;
            Ok(Some(SpiResult { tag: "LISTEN".into(), ..SpiResult::default() }))
        }
        S::Unlisten(channel) => {
            restricted_operation(cx, "UNLISTEN")?;
            cx.se.services.unlisten(channel.as_deref())?;
            Ok(Some(SpiResult { tag: "UNLISTEN".into(), ..SpiResult::default() }))
        }
        S::Deallocate(name) => {
            restricted_operation(cx, "DEALLOCATE")?;
            cx.se.services.deallocate_statement(name.as_deref())?;
            Ok(Some(SpiResult { tag: stmt.tag(), ..SpiResult::default() }))
        }
        S::Prepare(p) => {
            restricted_operation(cx, "PREPARE")?;
            cx.se.services.prepare_statement((**p).clone())?;
            Ok(Some(SpiResult { tag: "PREPARE".into(), ..SpiResult::default() }))
        }
        S::Notify { channel, payload } => {
            cx.se.services.notify(channel, payload.as_deref().unwrap_or(""))?;
            Ok(Some(SpiResult { tag: "NOTIFY".into(), ..SpiResult::default() }))
        }
        _ => Ok(None),
    }
}

/// After `SET search_path` the environment's search path must follow (later statements of the
/// same routine resolve names with it).
pub fn refresh_search_path(cx: &mut ExecContext, name: &str) -> Result<()> {
    // Query rewrite reads `row_security`: a statement analyzed from here on follows the new value.
    if name.eq_ignore_ascii_case("row_security")
        && let Some(value) = cx.se.guc.get("row_security") {
            let on = !matches!(value.as_str(), "off");
            cx.se.env = cx.se.env.clone().with_row_security(on);
            cx.stmt.tables.borrow_mut().clear();
        }
    // `session_replication_role` decides which rules fire, so a statement analyzed from here on follows it.
    if name.eq_ignore_ascii_case("session_replication_role") {
        let on = cx.se.guc.get("session_replication_role").as_deref() == Some("replica");
        cx.se.env = cx.se.env.clone().with_replica_role(on);
        cx.stmt.tables.borrow_mut().clear();
        return Ok(());
    }
    if !name.eq_ignore_ascii_case("search_path") {
        return Ok(());
    }
    let Some(value) = cx.se.guc.get("search_path") else { return Ok(()) };
    let path = pgarbor_catalog::search_path::SearchPath::parse(&value)?;
    let mut env = pgarbor_catalog::CatalogEnv::new(cx.se.env.snapshot().clone(), &path, cx.se.env.current_user())?;
    if let Some(temp) = cx.se.env.path().temp_namespace {
        env = env.with_temp_namespace(temp, &path)?;
    }
    let env = env
        .with_session(cx.se.env.session_user(), cx.se.env.database())
        .with_row_security(cx.se.env.row_security())
        .with_replica_role(cx.se.env.replica_role())
        .with_committed(cx.se.env.committed().cloned())
        .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
        .with_record_shapes(cx.se.env.shared_record_shapes());
    cx.se.env = env;
    cx.stmt.tables.borrow_mut().clear();
    Ok(())
}
