use super::*;
use crate::env::CatalogEnv;
use crate::testing;
use pgarbor_common::MemKv;

fn code(e: &PgError) -> String {
    e.sqlstate.code().to_string()
}

fn mk(kv: &mut MemKv, env: &CatalogEnv, spec: &CreateRoleSpec) -> Result<(Oid, CatalogEnv)> {
    let mut oid = 0;
    let (_, env) = testing::run(kv, env, |t| {
        oid = t.create_role(spec)?;
        Ok(())
    })?;
    Ok((oid, env))
}

fn grant_spec(role: Oid, member: Oid) -> MembershipSpec {
    MembershipSpec { role, member, grantor: 0, admin_option: None, inherit_option: None, set_option: None }
}

#[test]
fn only_complete_and_short_secrets_are_stored() {
    let secret = |iterations: &str| {
        format!("SCRAM-SHA-256${iterations}:wNFxNSk1hAXBkgub8py3bg==$65zC6E+R0U7tiYTC9+Wtq4Thw6gUDj3eDCINij8TflU=:rC1I7tcVugrHEY2DT0iPjGyjM4aJxkMM9n8WBxtUtHU=")
    };
    assert_eq!(check_password("").unwrap(), None);
    assert_eq!(check_password(&secret("4096")).unwrap(), Some(secret("4096")));
    assert!(check_password(&format!("md5{}", "a".repeat(32))).unwrap().is_some());
    assert!(check_password("SCRAM-SHA-256$4096:abc$def:ghi").is_err());
    assert!(check_password("hunter2").is_err());
    let e = check_password(&secret(&format!("{}4096", "0".repeat(400)))).unwrap_err();
    assert_eq!((e.sqlstate, e.message.as_str()), (SqlState::PROGRAM_LIMIT_EXCEEDED, "encrypted password is too long"));
    assert_eq!(e.detail.as_deref(), Some("Encrypted passwords must be no longer than 512 bytes."));
}

#[test]
fn closure_follows_inherit_edges_only_for_privs() {
    let e = |oid, role, member, inherit| RoleMembership {
        oid, role, member, grantor: 10, admin_option: false, inherit_option: inherit, set_option: true, dropped: false,
    };
    let edges = vec![e(1, 20, 21, true), e(2, 22, 20, false)];
    assert_eq!(roles_closure(&edges, 21, Recurse::Members, 0).0, vec![21, 20, 22]);
    assert_eq!(roles_closure(&edges, 21, Recurse::Privs, 0).0, vec![21, 20]);
}

#[test]
fn create_role_basic_and_errors() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut spec = CreateRoleSpec::new("alice");
    spec.can_login = true;
    let (oid, env) = mk(&mut kv, &env, &spec)?;
    let r = env.snapshot().role(oid).cloned().expect("role");
    assert_eq!(r.name, "alice");
    assert!(r.can_login && r.inherit && !r.superuser);

    let e = mk(&mut kv, &env, &CreateRoleSpec::new("alice")).err().expect("expected an error");
    assert_eq!(code(&e), "42710");
    assert_eq!(e.message, "role \"alice\" already exists");

    let e = mk(&mut kv, &env, &CreateRoleSpec::new("pg_x")).err().expect("expected an error");
    assert_eq!(code(&e), "42939");

    let mut p = CreateRoleSpec::new("bob");
    p.password = Some("plaintext".into());
    let e = mk(&mut kv, &env, &p).err().expect("expected an error");
    assert_eq!(code(&e), "22023");
    assert_eq!(e.message, "password is not hashed");

    p.password = Some(format!("md5{}", "0".repeat(32)));
    assert!(mk(&mut kv, &env, &p).is_ok());
    Ok(())
}

#[test]
fn a_creator_grants_the_role_to_itself_when_asked() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut spec = CreateRoleSpec::new("creator");
    spec.create_role = true;
    let (creator, env) = mk(&mut kv, &env, &spec)?;
    let env = env.with_current_user(creator, &crate::SearchPath::default())?;
    let mut spec = CreateRoleSpec::new("made");
    spec.self_grant = Some(SelfGrant { inherit: false, set: true });
    let (made, env) = mk(&mut kv, &env, &spec)?;
    let mut grants: Vec<_> = memberships(env.snapshot().data())
        .into_iter()
        .filter(|e| e.role == made)
        .map(|e| (e.grantor, e.admin_option, e.inherit_option, e.set_option))
        .collect();
    grants.sort_unstable();
    assert_eq!(grants, [(BOOTSTRAP_SUPERUSER, true, false, false), (creator, false, false, true)]);
    Ok(())
}

#[test]
fn grant_cycle_detected() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (a, env) = mk(&mut kv, &env, &CreateRoleSpec::new("a"))?;
    let (b, env) = mk(&mut kv, &env, &CreateRoleSpec::new("b"))?;
    let ab = grant_spec(a, b);
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_role(&ab))?;
    let ba = grant_spec(b, a);
    let e = testing::run(&mut kv, &env, |t| t.grant_role(&ba)).err().expect("expected an error");
    assert_eq!(code(&e), "0LP01");
    assert_eq!(e.message, "role \"b\" is a member of role \"a\"");
    let aa = grant_spec(a, a);
    let e = testing::run(&mut kv, &env, |t| t.grant_role(&aa)).err().expect("expected an error");
    assert_eq!(e.message, "role \"a\" is a member of role \"a\"");
    Ok(())
}

#[test]
fn grant_twice_notices_and_revoke_missing_warns() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (a, env) = mk(&mut kv, &env, &CreateRoleSpec::new("a"))?;
    let (b, env) = mk(&mut kv, &env, &CreateRoleSpec::new("b"))?;
    let g = grant_spec(a, b);
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_role(&g))?;
    let (res, env) = testing::run(&mut kv, &env, |t| t.grant_role(&g))?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(
        res.outcome.notices[0].message,
        "role \"b\" has already been granted membership in role \"a\" by role \"postgres\""
    );
    let (res, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&g, None, false))?;
    assert!(res.outcome.notices.is_empty());
    let (res, _env) = testing::run(&mut kv, &env, |t| t.revoke_role(&g, None, false))?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(
        res.outcome.notices[0].message,
        "role \"b\" has not been granted membership in role \"a\" by role \"postgres\""
    );
    Ok(())
}

/// Oracle: after `grant a to b with admin option`, each `revoke .. option for a from b` clears one
/// of the three flags of the pg_auth_members row and the row stays.
#[test]
fn revoke_option_clears_only_that_option() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (a, env) = mk(&mut kv, &env, &CreateRoleSpec::new("a"))?;
    let (b, mut env) = mk(&mut kv, &env, &CreateRoleSpec::new("b"))?;
    let mut g = grant_spec(a, b);
    g.admin_option = Some(true);
    env = testing::run(&mut kv, &env, |t| t.grant_role(&g))?.1;
    for (option, flags) in [
        (MembershipOption::Inherit, (true, false, true)),
        (MembershipOption::Set, (true, false, false)),
        (MembershipOption::Admin, (false, false, false)),
    ] {
        let (res, next) = testing::run(&mut kv, &env, |t| t.revoke_role(&g, Some(option), false))?;
        assert!(res.outcome.notices.is_empty());
        let rows: Vec<_> = res.snapshot.data().memberships.values().cloned().collect();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].admin_option, rows[0].inherit_option, rows[0].set_option), flags, "{option:?}");
        env = next;
    }
    Ok(())
}

#[test]
fn drop_role_rules() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (a, env) = mk(&mut kv, &env, &CreateRoleSpec::new("a"))?;
    let (b, env) = mk(&mut kv, &env, &CreateRoleSpec::new("b"))?;
    let g = grant_spec(a, b);
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_role(&g))?;

    let e = testing::run(&mut kv, &env, |t| t.drop_role(BOOTSTRAP_SUPERUSER)).err().expect("expected an error");
    assert_eq!(code(&e), "55006");
    assert_eq!(e.message, "current user cannot be dropped");

    let (res, _env) = testing::run(&mut kv, &env, |t| t.drop_role(a))?;
    assert!(res.snapshot.role(a).is_none());
    assert!(res.snapshot.data().memberships.is_empty());
    Ok(())
}

#[test]
fn rename_and_config() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (a, env) = mk(&mut kv, &env, &CreateRoleSpec::new("a"))?;
    let e = testing::run(&mut kv, &env, |t| t.rename_role(a, "pg_z")).err().expect("expected an error");
    assert_eq!(code(&e), "42939");
    let e = testing::run(&mut kv, &env, |t| t.rename_role(a, "postgres")).err().expect("expected an error");
    assert_eq!(code(&e), "42710");
    let (res, env) = testing::run(&mut kv, &env, |t| t.rename_role(a, "z"))?;
    assert_eq!(res.snapshot.role(a).map(|r| r.name.clone()), Some("z".to_string()));
    let (res, env) = testing::run(&mut kv, &env, |t| t.set_role_config(a, "work_mem", Some("1MB")))?;
    assert_eq!(res.snapshot.role(a).map(|r| r.config.clone()), Some(vec!["work_mem=1MB".to_string()]));
    let (res, _) = testing::run(&mut kv, &env, |t| t.set_role_config(a, "work_mem", None))?;
    assert!(res.snapshot.role(a).is_some_and(|r| r.config.is_empty()));
    Ok(())
}

#[test]
fn bootstrap_superuser_keeps_superuser() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ch = RoleChanges { superuser: Some(false), ..RoleChanges::default() };
    let e = testing::run(&mut kv, &env, |t| t.alter_role(BOOTSTRAP_SUPERUSER, &ch)).err().expect("expected an error");
    assert_eq!(e.message, "permission denied to alter role");
    Ok(())
}
