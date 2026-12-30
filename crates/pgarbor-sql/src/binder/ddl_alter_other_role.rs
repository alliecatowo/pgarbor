//! ALTER ROLE/USER/GROUP, ALTER DATABASE, and TABLESPACE binders.

use crate::extra_stmt::{
    AlterDatabaseAction, AlterTablespaceAction, ExtraStatement, RoleOptionAst, RoleOptionItem, RoutineSetting,
};
use crate::ir::{AlterAction, BoundCreateTablespace, BoundStatement, MoveAllInTablespace};
use pgarbor_catalog::ddl::spec::{RoleChanges, RoleMembersChange};
use pgarbor_catalog::ddl::tablespace::MovedKind;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, Datum, TypeId};
use sqlparser::ast::{AlterRoleOperation, AlterUser, Ident, Statement};

use super::super::context::Binder;
use super::{alter, ident_role, internal_wrong_stmt, noop};
use crate::diag;

/// `Statement::AlterRole` / `AlterUser`.
pub fn bind_alter_role(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::AlterRole { name, operation } => {
            let role = super::super::ddl_drop::owned_role_oid(b, name)?;
            match operation {
                AlterRoleOperation::RenameRole { role_name: new_id } => {
                    let new_name = b.ident(new_id);
                    rename_role_action(role, new_name)
                }
                AlterRoleOperation::AddMember { .. } => {
                    Err(diag::syntax_error_near("ADD", None))
                }
                AlterRoleOperation::DropMember { .. } => {
                    Err(diag::syntax_error_near("DROP", None))
                }
                // Unreachable: `parser_extra_alter.rs` routes all non-RENAME ALTER ROLE/USER to `ExtraStatement::AlterRole`.
                AlterRoleOperation::WithOptions { .. } => {
                    Err(internal_wrong_stmt("bind_alter_role"))
                }
                // Parsed by `parser_extra` (`ExtraStatement::AlterRoleSetting`).
                AlterRoleOperation::Set { .. } | AlterRoleOperation::Reset { .. } => {
                    Err(internal_wrong_stmt("bind_alter_role"))
                }
            }
        }
        Statement::AlterUser(au) => alter_user(b, au),
        _ => Err(internal_wrong_stmt("bind_alter_role")),
    }
}

/// `ExtraStatement::AlterDatabase`.
pub fn bind_alter_database(b: &mut Binder, name: &Ident, action: &AlterDatabaseAction) -> Result<BoundStatement> {
    let env = b.env;
    let db = b.ident(name);
    if let AlterDatabaseAction::Options(options) = action {
        let options = super::super::ddl_objects::bind_alter_database_options(db.clone(), options)?;
        if !matches!(options, AlterAction::DatabaseTablespace { .. }) && env.snapshot().database_by_name(&db).is_none() {
            return Err(errors::database_does_not_exist(&db));
        }
        return Ok(alter(options));
    }
    // SET TABLESPACE checks the transaction block before the database lookup (executor), so it is
    // bound without the lookup here.
    if !matches!(action, AlterDatabaseAction::SetTablespace(_)) && env.snapshot().database_by_name(&db).is_none() {
        return Err(errors::database_does_not_exist(&db));
    }
    match action {
        AlterDatabaseAction::SetTablespace(id) => {
            let tablespace = b.ident(id);
            Ok(alter(AlterAction::DatabaseTablespace { name: db, tablespace }))
        }
        AlterDatabaseAction::RefreshCollationVersion => Ok(alter(AlterAction::DatabaseRefreshCollation { name: db })),
        AlterDatabaseAction::Setting(change) => {
            super::super::routine::emit_setting_warnings(b, change);
            Ok(alter(AlterAction::DatabaseConfig { name: db, change: super::super::routine::stored_change(change) }))
        }
        AlterDatabaseAction::RenameTo(id) => {
            let new_name = b.ident(id);
            if db == b.ctx.session.database {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "current database cannot be renamed"));
            }
            Ok(alter(AlterAction::RenameDatabase { name: db, new_name }))
        }
        AlterDatabaseAction::OwnerTo(id) => {
            let new_owner = ident_role(b, id)?;
            Ok(alter(AlterAction::DatabaseOwner { name: db, new_owner }))
        }
        // Bound above.
        AlterDatabaseAction::Options(_) => Err(PgError::internal("binder: database options were not bound")),
    }
}

/// `CREATE`, `DROP` and `ALTER TABLESPACE`. Names are looked up when the statement runs, after the check that it is
/// not in a transaction block.
pub fn bind_tablespace(b: &mut Binder, stmt: &ExtraStatement) -> Result<BoundStatement> {
    match stmt {
        ExtraStatement::CreateTablespace { name, owner, location, options } => {
            let owner = match owner {
                Some(id) if id.quote_style.is_none() => match id.value.to_ascii_lowercase().as_str() {
                    "current_user" | "current_role" => b.env.snapshot().role_name(b.env.current_user()).map(str::to_string),
                    "session_user" => b.env.snapshot().role_name(b.env.session_user()).map(str::to_string),
                    _ => Some(b.ident(id)),
                },
                Some(id) => Some(b.ident(id)),
                None => None,
            };
            Ok(BoundStatement::CreateTablespace(Box::new(BoundCreateTablespace {
                name: b.ident(name),
                owner,
                location: location.clone(),
                options: options.clone(),
            })))
        }
        ExtraStatement::DropTablespace { name, if_exists } => {
            Ok(BoundStatement::DropTablespace { name: b.ident(name), if_exists: *if_exists })
        }
        ExtraStatement::AlterTablespace { name, action } => {
            let name = b.ident(name);
            Ok(alter(match action {
                AlterTablespaceAction::RenameTo(id) => AlterAction::RenameTablespace { name, new_name: b.ident(id) },
                AlterTablespaceAction::OwnerTo(id) => {
                    let new_owner = ident_role(b, id)?;
                    let space = b.env.snapshot().tablespace_by_name(&name).map(|t| t.oid);
                    let space = space.ok_or_else(|| errors::tablespace_does_not_exist(&name))?;
                    AlterAction::Owner { addr: ObjectAddress::new(ObjClass::Tablespace, space), new_owner }
                }
                AlterTablespaceAction::SetOptions(set) => {
                    AlterAction::TablespaceOptions { name, set: set.clone(), reset: Vec::new() }
                }
                AlterTablespaceAction::ResetOptions(names) => {
                    if names.iter().any(|n| n.contains('=')) {
                        let e = "RESET must not include values for parameters";
                        return Err(PgError::new(SqlState::SYNTAX_ERROR, e));
                    }
                    AlterAction::TablespaceOptions { name, set: Vec::new(), reset: names.clone() }
                }
            }))
        }
        _ => Err(PgError::internal("bind_tablespace: not a tablespace statement")),
    }
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE`.
pub fn bind_alter_all_in_tablespace(
    b: &mut Binder,
    kind: MovedKind,
    from: &Ident,
    owners: &[Ident],
    to: &Ident,
    nowait: bool,
) -> Result<BoundStatement> {
    let owners = owners.iter().map(|id| ident_role(b, id)).collect::<Result<Vec<_>>>()?;
    let (from, to) = (b.ident(from), b.ident(to));
    Ok(alter(AlterAction::MoveAllInTablespace(MoveAllInTablespace { kind, from, owners, to, nowait })))
}

fn rename_role_action(role: Oid, new_name: String) -> Result<BoundStatement> {
    if new_name.starts_with("pg_") {
        return Err(errors::reserved_role_name(&new_name));
    }
    Ok(alter(AlterAction::RenameRole { role, new_name }))
}

/// `timestamptz` input of a VALID UNTIL string, as microseconds since 2000-01-01 UTC.
fn timestamptz_input(b: &Binder, text: &str) -> Result<i64> {
    let d = pgarbor_types::io::input(&b.io_ctx(), TypeId::of(oids::TIMESTAMPTZ), text)?;
    match d {
        Datum::TimestampTz(us) => Ok(us),
        _ => Err(PgError::internal("timestamptz input produced a non-timestamp value")),
    }
}

/// The name behind a `RoleSpec`; the keywords stand for the current or session user.
fn member_name(b: &mut Binder, id: &Ident) -> String {
    let user = match id.value.to_ascii_lowercase().as_str() {
        _ if id.quote_style.is_some() => None,
        "current_user" | "current_role" => Some(b.env.current_user()),
        "session_user" => Some(b.env.session_user()),
        _ => None,
    };
    let user = user.and_then(|oid| b.env.snapshot().role_name(oid)).map(str::to_string);
    user.unwrap_or_else(|| b.ident(id))
}

/// `ExtraStatement::RenameGroup`.
pub fn bind_rename_group(b: &mut Binder, name: &Ident, new_name: &Ident) -> Result<BoundStatement> {
    let role = super::super::ddl_drop::owned_role_oid(b, name)?;
    rename_role_action(role, b.ident(new_name))
}

/// ALTER ROLE option list -> `RoleChanges` (PG `AlterRole` option handling: a repeated option is
/// 42601 `conflicting or redundant options` at the repeat, `CONNECTION LIMIT` below -1 is 22023).
fn role_changes(b: &mut Binder, options: &[RoleOptionItem]) -> Result<RoleChanges> {
    let mut ch = RoleChanges::default();
    let mut seen: Vec<&'static str> = Vec::new();
    let mut conflict = |key: &'static str, item: &RoleOptionItem| -> Result<()> {
        if seen.contains(&key) {
            return Err(diag::syntax("conflicting or redundant options", item.pos));
        }
        seen.push(key);
        Ok(())
    };
    let mut valid_until: Option<(&str, Option<u32>)> = None;
    for item in options {
        match &item.option {
            RoleOptionAst::Superuser(v) => {
                conflict("superuser", item)?;
                ch.superuser = Some(*v);
            }
            RoleOptionAst::CreateDb(v) => {
                conflict("createdb", item)?;
                ch.create_db = Some(*v);
            }
            RoleOptionAst::CreateRole(v) => {
                conflict("createrole", item)?;
                ch.create_role = Some(*v);
            }
            RoleOptionAst::Inherit(v) => {
                conflict("inherit", item)?;
                ch.inherit = Some(*v);
            }
            RoleOptionAst::Login(v) => {
                conflict("canlogin", item)?;
                ch.can_login = Some(*v);
            }
            RoleOptionAst::Replication(v) => {
                conflict("isreplication", item)?;
                ch.replication = Some(*v);
            }
            RoleOptionAst::BypassRls(v) => {
                conflict("bypassrls", item)?;
                ch.bypass_rls = Some(*v);
            }
            RoleOptionAst::ConnectionLimit(v) => {
                conflict("connectionlimit", item)?;
                ch.conn_limit = Some(*v);
            }
            RoleOptionAst::Password(p) => {
                conflict("password", item)?;
                ch.password = Some(p.clone());
            }
            RoleOptionAst::ValidUntil(t) => {
                conflict("validUntil", item)?;
                valid_until = Some((t.as_str(), item.pos));
            }
            RoleOptionAst::RoleMembers(members) => {
                conflict("rolemembers", item)?;
                let members = members.iter().map(|m| member_name(b, m)).collect();
                ch.members = Some(RoleMembersChange { drop: false, members });
            }
            // The parser does not produce the CREATE-only options for ALTER ROLE.
            RoleOptionAst::AddRoleTo(_) | RoleOptionAst::AdminMembers(_) | RoleOptionAst::Sysid => {
                return Err(diag::syntax("syntax error", item.pos));
            }
        }
    }
    if let Some(limit) = ch.conn_limit
        && limit < -1 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid connection limit: {limit}")));
        }
    if let Some((text, pos)) = valid_until {
        let _ = pos; // PG evaluates the VALID UNTIL string without a statement position
        let us = timestamptz_input(b, text)?;
        ch.valid_until = Some(Some(us));
    }
    Ok(ch)
}

/// `ExtraStatement::AlterRole`: `ALTER ROLE|USER r [WITH] options`. The target role is resolved after
/// the option list is checked (PG `AlterRole`); `CURRENT_USER` / `CURRENT_ROLE` / `SESSION_USER` are
/// the keyword roles.
pub fn bind_alter_role_options(
    b: &mut Binder,
    name: &Ident,
    options: &[RoleOptionItem],
    drop_members: bool,
) -> Result<BoundStatement> {
    let mut changes = role_changes(b, options)?;
    if let Some(change) = &mut changes.members {
        change.drop = drop_members;
    }
    let role = if name.quote_style.is_none() {
        match name.value.to_ascii_lowercase().as_str() {
            "current_user" | "current_role" => b.env.current_user(),
            "session_user" => b.env.session_user(),
            _ => ident_role(b, name)?,
        }
    } else {
        ident_role(b, name)?
    };
    Ok(alter(AlterAction::Role { role, changes }))
}

/// `ExtraStatement::AlterRoleSetting`.
pub fn bind_alter_role_setting(
    b: &mut Binder,
    name: &Ident,
    database: Option<&Ident>,
    change: &RoutineSetting,
) -> Result<BoundStatement> {
    // A RoleSpec, or ALL for every role.
    let role = if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("all") {
        0
    } else {
        super::super::ddl_drop::owned_role_oid(b, name)?
    };
    let database = database.map(|d| b.ident(d));
    super::super::routine::emit_setting_warnings(b, change);
    Ok(alter(AlterAction::RoleConfig { role, database, change: super::super::routine::stored_change(change) }))
}

/// ALTER USER (sqlparser `AlterUser`): the PostgreSQL subset (rename, password) is bound; the
/// Snowflake/MFA/policy/tag clauses are not PostgreSQL syntax and return 42601.
fn alter_user(b: &mut Binder, au: &AlterUser) -> Result<BoundStatement> {
    let env = b.env;
    let uname = b.ident(&au.name);
    // Match sqlparser 0.63 `parse_alter_user` clause order (parser/alter.rs:155-295).
    let non_pg = if au.reset_password {
        Some("RESET")
    } else if au.abort_all_queries {
        Some("ABORT")
    } else if au.add_role_delegation.is_some() {
        Some("ADD")
    } else if au.remove_role_delegation.is_some() {
        Some("REMOVE")
    } else if au.enroll_mfa {
        Some("ENROLL")
    } else if au.set_default_mfa_method.is_some() {
        Some("SET")
    } else if au.remove_mfa_method.is_some() {
        Some("REMOVE")
    } else if au.modify_mfa_method.is_some() {
        Some("MODIFY")
    } else if au.add_mfa_method_otp.is_some() {
        Some("ADD")
    } else if au.set_policy.is_some() {
        Some("SET")
    } else if au.unset_policy.is_some() {
        Some("UNSET")
    } else if !au.set_tag.options.is_empty() {
        Some("SET")
    } else if !au.unset_tag.is_empty() {
        Some("UNSET")
    } else if !au.set_props.options.is_empty() {
        Some("SET")
    } else if !au.unset_props.is_empty() {
        Some("UNSET")
    } else {
        None
    };
    if let Some(keyword) = non_pg {
        return Err(diag::syntax_error_near(keyword, None));
    }
    if env.snapshot().role_by_name(&uname).is_none() {
        if au.if_exists {
            return Ok(noop("ALTER ROLE", errors::role_does_not_exist_skipping(&uname)));
        }
        return Err(errors::role_does_not_exist(&uname));
    }
    let role = env.role_oid(&uname)?;
    if let Some(new_id) = &au.rename_to {
        if au.password.is_some() {
            return Err(diag::syntax_error_near("PASSWORD", None));
        }
        let new_name = b.ident(new_id);
        return rename_role_action(role, new_name);
    }
    let mut changes = RoleChanges::default();
    if let Some(p) = &au.password {
        changes.password = Some(p.password.clone());
    }
    Ok(alter(AlterAction::Role { role, changes }))
}
