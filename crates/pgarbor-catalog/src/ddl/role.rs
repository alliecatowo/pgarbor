//! Roles and role membership: CREATE/ALTER/DROP ROLE, ALTER ROLE ... SET, GRANT/REVOKE role.
//! Lease CAT-10. PG sources: `commands/user.c` (`CreateRole`, `AlterRole`, `DropRole`,
//! `RenameRole`, `GrantRole`, `AddRoleMems`, `DelRoleMems`, `check_role_membership_authorization`,
//! `roleSpecsToIds`), `utils/adt/acl.c` (`is_admin_of_role`, `roles_is_member_of`).
//!
//! Roles are CLUSTER-wide in PG; in PGArbor they live in the branch catalog like everything else (a
//! branch forks its roles). Predefined roles (`pg_monitor`, `pg_read_all_data`, ...) are builtin (not
//! persisted): they cannot be created, renamed, altered or dropped (CREATE/RENAME to a `pg_` name:
//! 42939 `errors::reserved_role_name`; ALTER/DROP of a builtin role: 42501
//! `errors::permission_denied_to("alter role")` / `("drop role")` with DETAIL `The role "pg_x" is reserved.`
//! style text from PG 18 `user.c`).
//!
//! Oracle-verified (PG 18.6):
//! - `create role postgres` -> 42710 `role "postgres" already exists` (`errors::role_already_exists`)
//! - `create role pg_x` -> 42939 `role name "pg_x" is reserved` DETAIL `Role names starting with "pg_" are reserved.`
//! - `drop role nosuch` -> 42704 `role "nosuch" does not exist`; IF EXISTS -> NOTICE `role "nosuch" does not exist, skipping`
//! - `drop role` of the current user -> 55006 `current user cannot be dropped`
//! - dropping a role that owns objects -> 2BP01 `role "r" cannot be dropped because some objects
//!   depend on it` DETAIL `owner of table zz.t` lines (`errors::role_cannot_be_dropped`; every object
//!   whose `owner` is the role, in OID order, described by `describe`; plus `privileges for ...` for
//!   ACL grants to the role)
//! - GRANT creating a cycle -> 0LP01 `role "a" is a member of role "b"` (`errors::circular_membership`)
//!
//! Implementation notes (CAT-10):
//! - `MembershipSpec` carries plain booleans, so for an EXISTING grant `admin_option = true` counts as
//!   "ADMIN specified" and `set_option = false` as "SET specified" (their non-default values);
//!   `inherit_option` is explicit when `Some`. A new row uses the spec values (PG defaults: admin false,
//!   set true, inherit = member's `inherit`).
//! - `MembershipSpec::grantor` 0, or equal to the current user, means "not specified" (PG infers the
//!   grantor: the bootstrap superuser for superusers, else the best admin of the role).
//! - Builtin `pg_auth_members` rows can be overridden by OID or tombstoned with `DroppedBuiltin`.
//! - DROP ROLE of a pinned role (OID below 16384) after the permission checks: 2BP01 `cannot drop role
//!   pg_x because it is required by the database system` (PG `checkSharedDependencies`).
use crate::acl::RoleGraph;
use crate::model::ext::{ExtObject, RoleSetting};
use super::spec::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PG_DATABASE_OWNER};
use crate::data::CatalogData;
use crate::errors;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_types::crypto::{password_type, PasswordType};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState, FIRST_NORMAL_OID};

// ------------------------------------------------------------------ private helpers (free functions:
// inherent method names would collide with other leases' private methods on `CatalogTxn`).

/// The attributes of a role the checks below need.
#[derive(Clone, Debug)]
struct Attrs {
    name: String,
    superuser: bool,
    inherit: bool,
    create_role: bool,
    create_db: bool,
    replication: bool,
    bypass_rls: bool,
    password: Option<String>,
}

fn attrs(d: &CatalogData, oid: Oid) -> Option<Attrs> {
    if let Some(r) = d.roles.get(&oid) {
        return Some(Attrs {
            name: r.name.clone(),
            superuser: r.superuser,
            inherit: r.inherit,
            create_role: r.create_role,
            create_db: r.create_db,
            replication: r.replication,
            bypass_rls: r.bypass_rls,
            password: r.password.clone(),
        });
    }
    crate::builtin::ROLES.iter().find(|b| b.oid == oid).map(|b| Attrs {
        name: b.name.to_string(),
        superuser: b.superuser,
        inherit: b.inherit,
        create_role: b.create_role,
        create_db: b.create_db,
        replication: b.replication,
        bypass_rls: b.bypass_rls,
        password: None,
    })
}

fn name_of(d: &CatalogData, oid: Oid) -> String {
    attrs(d, oid).map(|a| a.name).unwrap_or_else(|| format!("unknown (OID={oid})"))
}

/// Superuser check (`superuser_arg`): the bootstrap superuser always is.
fn is_super(d: &CatalogData, oid: Oid) -> bool {
    oid == BOOTSTRAP_SUPERUSER || attrs(d, oid).is_some_and(|a| a.superuser)
}

pub(super) fn has_createrole(d: &CatalogData, oid: Oid) -> bool {
    is_super(d, oid) || attrs(d, oid).is_some_and(|a| a.create_role)
}

fn has_createdb(d: &CatalogData, oid: Oid) -> bool {
    is_super(d, oid) || attrs(d, oid).is_some_and(|a| a.create_db)
}

fn has_replication(d: &CatalogData, oid: Oid) -> bool {
    is_super(d, oid) || attrs(d, oid).is_some_and(|a| a.replication)
}

fn has_bypassrls(d: &CatalogData, oid: Oid) -> bool {
    is_super(d, oid) || attrs(d, oid).is_some_and(|a| a.bypass_rls)
}

fn role_name_taken(d: &CatalogData, name: &str) -> bool {
    // A stored row replaces its built-in one, so a renamed bootstrap role frees its old name.
    d.roles.values().any(|r| r.name == name)
        || crate::builtin::ROLES.iter().any(|b| b.name == name && !d.roles.contains_key(&b.oid))
}

fn notice_msg(state: SqlState, msg: String) -> PgError {
    PgError::new(state, msg).with_severity(Severity::Notice)
}

fn warning_msg(msg: String) -> PgError {
    PgError::new(SqlState::WARNING, msg).with_severity(Severity::Warning)
}

fn invalid_grant_operation(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState(*b"0LP01"), msg)
}

fn reserved_name(name: &str) -> bool {
    name.starts_with("pg_")
}

/// The longest password hash that is stored (PG `MAX_ENCRYPTED_PASSWORD_LEN`).
const MAX_ENCRYPTED_PASSWORD_LEN: usize = 512;

/// Validate a password for storage. `Ok(None)` = cleared (empty string; the caller queues the NOTICE).
fn check_password(p: &str) -> Result<Option<String>> {
    if p.is_empty() {
        return Ok(None);
    }
    if password_type(p) == PasswordType::Plaintext {
        return Err(errors::password_not_hashed());
    }
    if p.len() > MAX_ENCRYPTED_PASSWORD_LEN {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "encrypted password is too long")
            .with_detail(format!("Encrypted passwords must be no longer than {MAX_ENCRYPTED_PASSWORD_LEN} bytes.")));
    }
    Ok(Some(p.to_string()))
}

pub const MD5_PASSWORD_WARNING: &str = "setting an MD5-encrypted password";

/// PG `encrypt_password`: storing an MD5 verifier warns.
fn md5_password_warning() -> PgError {
    PgError::new(SqlState(*b"01P01"), MD5_PASSWORD_WARNING)
        .with_severity(Severity::Warning)
        .with_detail("MD5 password support is deprecated and will be removed in a future release of PostgreSQL.")
        .with_hint("Refer to the PostgreSQL documentation for details about migrating to another password type.")
}

fn empty_password_notice() -> PgError {
    notice_msg(SqlState::SUCCESSFUL_COMPLETION, "empty string is not a valid password, clearing password".to_string())
}

fn check_conn_limit(limit: i32) -> Result<()> {
    if limit < -1 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid connection limit: {limit}")));
    }
    Ok(())
}

/// Builtin `pg_auth_members` rows (read-only edges).
fn builtin_memberships() -> Vec<RoleMembership> {
    let mut out = Vec::new();
    for row in crate::builtin::AUTH_MEMBERS.rows {
        let oid = |i: usize| row.get(i).copied().flatten().and_then(|s| s.parse::<Oid>().ok());
        let flag = |i: usize| row.get(i).copied().flatten().is_some_and(|s| s == "t");
        if let (Some(o), Some(r), Some(m), Some(g)) = (oid(0), oid(1), oid(2), oid(3)) {
            out.push(RoleMembership {
                oid: o, role: r, member: m, grantor: g,
                admin_option: flag(4), inherit_option: flag(5), set_option: flag(6), dropped: false,
            });
        }
    }
    out
}

/// All effective memberships: builtin rows (excluding overridden/dropped OIDs) plus live persisted rows, in OID order.
pub(crate) fn memberships(d: &CatalogData) -> Vec<RoleMembership> {
    let mut v: Vec<RoleMembership> = builtin_memberships().into_iter().filter(|b| !d.memberships.contains_key(&b.oid)).collect();
    v.extend(d.memberships.values().filter(|m| !m.dropped).cloned());
    v.sort_by_key(|m| m.oid); v
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recurse {
    Members,
    Privs,
}

/// PG `roles_is_member_of`: (closure list starting with `start`, first role found holding ADMIN OPTION on
/// `admin_of` or 0).
fn roles_closure(edges: &[RoleMembership], start: Oid, kind: Recurse, admin_of: Oid) -> (Vec<Oid>, Oid) {
    let mut list = vec![start];
    let mut admin_role: Oid = 0;
    let mut i = 0;
    while i < list.len() {
        let memberid = list[i];
        i += 1;
        for e in edges.iter().filter(|e| e.member == memberid) {
            if admin_of != 0 && e.role == admin_of && e.admin_option && admin_role == 0 {
                admin_role = memberid;
            }
            if kind == Recurse::Privs && !e.inherit_option {
                continue;
            }
            if !list.contains(&e.role) {
                list.push(e.role);
            }
        }
    }
    (list, admin_role)
}

pub(crate) fn is_admin_of_role(d: &CatalogData, member: Oid, role: Oid) -> bool {
    if is_super(d, member) {
        return true;
    }
    if member == role {
        return false;
    }
    roles_closure(&memberships(d), member, Recurse::Members, role).1 != 0
}

/// PG `has_admin_privs_of_role`: ADMIN OPTION on `role` reached through roles whose privileges `member`
/// inherits. Unlike `is_admin_of_role`, this is the test that a grantor can be chosen for, so a role
/// that passes it always has a grantor (see `select_best_admin`).
pub(crate) fn has_admin_privs_of_role(d: &CatalogData, member: Oid, role: Oid) -> bool {
    is_super(d, member) || select_best_admin(d, member, role) != 0
}

fn select_best_admin(d: &CatalogData, member: Oid, role: Oid) -> Oid {
    if member == role {
        return 0;
    }
    roles_closure(&memberships(d), member, Recurse::Privs, role).1
}

fn has_privs_of_role(d: &CatalogData, member: Oid, role: Oid) -> bool {
    member == role
        || is_super(d, member)
        || roles_closure(&memberships(d), member, Recurse::Privs, 0).0.contains(&role)
}

fn is_member_of_role_nosuper(d: &CatalogData, member: Oid, role: Oid) -> bool {
    member == role || roles_closure(&memberships(d), member, Recurse::Members, 0).0.contains(&role)
}

/// PG `check_role_membership_authorization`.
fn check_membership_authorization(d: &CatalogData, current: Oid, roleid: Oid, is_grant: bool) -> Result<()> {
    let rn = name_of(d, roleid);
    if is_grant && roleid == PG_DATABASE_OWNER {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("role \"{rn}\" cannot have explicit members")));
    }
    let verb = if is_grant { "grant" } else { "revoke" };
    if is_super(d, roleid) {
        if !is_super(d, current) {
            return Err(errors::permission_denied_to(&format!("{verb} role \"{rn}\"")).with_detail(format!(
                "Only roles with the SUPERUSER attribute may {verb} roles with the SUPERUSER attribute."
            )));
        }
    } else if !has_admin_privs_of_role(d, current, roleid) {
        return Err(errors::permission_denied_to(&format!("{verb} role \"{rn}\""))
            .with_detail(format!("Only roles with the ADMIN option on role \"{rn}\" may {verb} this role.")));
    }
    Ok(())
}

/// PG `check_role_grantor`: validate or infer the grantor (`grantor` 0 = not specified).
fn check_role_grantor(d: &CatalogData, current: Oid, roleid: Oid, grantor: Oid, is_grant: bool) -> Result<Oid> {
    if grantor == 0 {
        if is_super(d, current) {
            return Ok(BOOTSTRAP_SUPERUSER);
        }
        let g = select_best_admin(d, current, roleid);
        if g == 0 {
            return Err(PgError::internal("no possible grantors"));
        }
        return Ok(g);
    }
    let gname = name_of(d, grantor);
    if is_grant {
        if !has_privs_of_role(d, current, grantor) {
            return Err(errors::permission_denied_to(&format!("grant privileges as role \"{gname}\""))
                .with_detail(format!("Only roles with privileges of role \"{gname}\" may grant privileges as this role.")));
        }
        if grantor != BOOTSTRAP_SUPERUSER && select_best_admin(d, grantor, roleid) != grantor {
            return Err(errors::permission_denied_to(&format!("grant privileges as role \"{gname}\""))
                .with_detail(format!("The grantor must have the ADMIN option on role \"{}\".", name_of(d, roleid))));
        }
    } else if !has_privs_of_role(d, current, grantor) {
        return Err(errors::permission_denied_to(&format!("revoke privileges granted by role \"{gname}\""))
            .with_detail(format!("Only roles with privileges of role \"{gname}\" may revoke privileges granted by this role.")));
    }
    Ok(grantor)
}

/// A grantor equal to the current user means "not specified" (the executor fills the current user in).
fn normalize_grantor(current: Oid, grantor: Oid) -> Oid {
    if grantor == current {
        0
    } else {
        grantor
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RevokeAction {
    Noop,
    DeleteGrant,
    RemoveAdmin,
    RemoveInherit,
    RemoveSet,
}

fn dependent_privileges_exist() -> PgError {
    PgError::new(SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "dependent privileges exist")
        .with_hint("Use CASCADE to revoke them too.")
}

/// PG `plan_recursive_revoke`.
fn plan_recursive_revoke(
    mem: &[RoleMembership],
    actions: &mut [RevokeAction],
    index: usize,
    admin_only: bool,
    cascade: bool,
) -> Result<()> {
    if actions[index] == RevokeAction::DeleteGrant {
        return Ok(());
    }
    if actions[index] == RevokeAction::RemoveAdmin && admin_only {
        return Ok(());
    }
    let m = &mem[index];
    if !admin_only {
        actions[index] = RevokeAction::DeleteGrant;
        if !m.admin_option {
            return Ok(());
        }
    } else {
        if !m.admin_option {
            return Ok(());
        }
        actions[index] = RevokeAction::RemoveAdmin;
    }
    let would_still_have_admin =
        mem.iter().enumerate().any(|(i, e)| e.member == m.member && e.admin_option && actions[i] == RevokeAction::Noop);
    if would_still_have_admin {
        return Ok(());
    }
    for i in 0..mem.len() {
        if mem[i].grantor == m.member && actions[i] != RevokeAction::DeleteGrant {
            if !cascade {
                return Err(dependent_privileges_exist());
            }
            plan_recursive_revoke(mem, actions, i, false, cascade)?;
        }
    }
    Ok(())
}

/// PG `plan_single_revoke`: false if no matching grant. `option` None revokes the whole membership.
fn plan_single_revoke(
    mem: &[RoleMembership],
    actions: &mut [RevokeAction],
    member: Oid,
    grantor: Oid,
    option: Option<MembershipOption>,
    cascade: bool,
) -> Result<bool> {
    for i in 0..mem.len() {
        if mem[i].member == member && mem[i].grantor == grantor {
            match option {
                // Grants made by the member do not depend on these two options: no recursion.
                Some(MembershipOption::Inherit) => actions[i] = RevokeAction::RemoveInherit,
                Some(MembershipOption::Set) => actions[i] = RevokeAction::RemoveSet,
                Some(MembershipOption::Admin) => plan_recursive_revoke(mem, actions, i, true, cascade)?,
                None => plan_recursive_revoke(mem, actions, i, false, cascade)?,
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// PG `plan_member_revoke` (always CASCADE).
fn plan_member_revoke(mem: &[RoleMembership], actions: &mut [RevokeAction], member: Oid) -> Result<()> {
    for i in 0..mem.len() {
        if mem[i].member == member {
            plan_recursive_revoke(mem, actions, i, false, true)?;
        }
    }
    Ok(())
}

/// Options of one GRANT role (`None` = not specified; insert defaults: admin false, set true, inherit =
/// member's `rolinherit`).
#[derive(Clone, Copy, Default)]
struct GrantOpts {
    admin: Option<bool>,
    inherit: Option<bool>,
    set: Option<bool>,
}

fn already_granted_notice(d: &CatalogData, member: Oid, rolename: &str, grantor: Oid) -> PgError {
    notice_msg(
        SqlState::SUCCESSFUL_COMPLETION,
        format!(
            "role \"{}\" has already been granted membership in role \"{}\" by role \"{}\"",
            name_of(d, member),
            rolename,
            name_of(d, grantor)
        ),
    )
}

/// PG `AddRoleMems`: add `members` to `roleid`. `grantor_in` 0 = infer.
fn add_role_mems(
    txn: &mut CatalogTxn<'_>,
    current: Oid,
    roleid: Oid,
    members: &[Oid],
    grantor_in: Oid,
    opts: GrantOpts,
) -> Result<()> {
    let grantor = check_role_grantor(&txn.data, current, roleid, grantor_in, true)?;
    let rolename = name_of(&txn.data, roleid);

    for &m in members {
        if m == PG_DATABASE_OWNER {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("role \"{}\" cannot be a member of any role", name_of(&txn.data, m)),
            ));
        }
        if is_member_of_role_nosuper(&txn.data, roleid, m) {
            return Err(errors::circular_membership(&rolename, &name_of(&txn.data, m)));
        }
    }

    if opts.admin.unwrap_or(false) && grantor != BOOTSTRAP_SUPERUSER {
        let mem: Vec<RoleMembership> = memberships(&txn.data).into_iter().filter(|e| e.role == roleid).collect();
        let mut actions = vec![RevokeAction::Noop; mem.len()];
        let back = || invalid_grant_operation("ADMIN option cannot be granted back to your own grantor");
        for &m in members {
            if m == BOOTSTRAP_SUPERUSER {
                return Err(back());
            }
            plan_member_revoke(&mem, &mut actions, m)?;
        }
        let still = mem
            .iter()
            .enumerate()
            .any(|(i, e)| actions[i] == RevokeAction::Noop && e.member == grantor && e.admin_option);
        if !still {
            return Err(back());
        }
    }

    let builtin: Vec<RoleMembership> = builtin_memberships().into_iter().filter(|b| !txn.data.memberships.contains_key(&b.oid)).collect();
    for &m in members {
        let existing = txn
            .data
            .memberships
            .values()
            .find(|e| !e.dropped && e.role == roleid && e.member == m && e.grantor == grantor)
            .or_else(|| builtin.iter().find(|e| e.role == roleid && e.member == m && e.grantor == grantor))
            .cloned();
        if let Some(mut e) = existing {
            let mut changed = false;
            if let Some(a) = opts.admin
                && e.admin_option != a {
                    e.admin_option = a;
                    changed = true;
                }
            if let Some(i) = opts.inherit
                && e.inherit_option != i {
                    e.inherit_option = i;
                    changed = true;
                }
            if let Some(s) = opts.set
                && e.set_option != s {
                    e.set_option = s;
                    changed = true;
                }
            if !changed {
                let n = already_granted_notice(&txn.data, m, &rolename, grantor);
                txn.notice(n);
                continue;
            }
            txn.put(CatalogObject::RoleMembership(e))?;
            continue;
        }
        let member_inherit =
            attrs(&txn.data, m).map(|a| a.inherit).ok_or_else(|| errors::cache_lookup_failed("role", m))?;
        let oid = txn.new_oid()?;
        txn.put(CatalogObject::RoleMembership(RoleMembership {
            oid, role: roleid, member: m, grantor,
            admin_option: opts.admin.unwrap_or(false),
            inherit_option: opts.inherit.unwrap_or(member_inherit),
            set_option: opts.set.unwrap_or(true),
            dropped: false,
        }))?;
    }
    Ok(())
}

fn builtin_role_error(action: &str, name: &str) -> PgError {
    errors::permission_denied_to(action).with_detail(format!("The role \"{name}\" is reserved."))
}


#[path = "role_txn.rs"]
mod role_txn;

#[cfg(test)]
#[path = "role_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "role_builtin_tests.rs"]
mod builtin_membership_tests;
