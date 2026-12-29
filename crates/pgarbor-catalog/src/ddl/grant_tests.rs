use super::*;
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::testing;
use crate::env::CatalogEnv;
use crate::search_path::ResolvedSearchPath;
use pgarbor_types::TypeId;

const POSTGRES: Oid = 10;
const PUBLIC: Oid = 0;

fn table_spec(name: &str) -> CreateTableSpec {
    CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: POSTGRES,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(23))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

fn grant_spec(target: GrantTarget, privileges: PrivilegeSet, grantees: Vec<Oid>, columns: Vec<i16>) -> GrantSpec {
    GrantSpec {
        target,
        privileges,
        grantees,
        grant_option: false,
        grantor: POSTGRES,
        columns,
        cascade: false,
    }
}

fn table_oid(env: &crate::env::CatalogEnv, name: &str) -> Result<Oid> {
    env.snapshot()
        .data()
        .relations
        .values()
        .find(|r| r.name == name)
        .map(|r| r.oid)
        .ok_or_else(|| PgError::internal(format!("no relation {name}")))
}

fn stored_acl(env: &crate::env::CatalogEnv, oid: Oid) -> Result<Option<Acl>> {
    env.snapshot()
        .relation(oid)
        .map(|r| r.acl.clone())
        .ok_or_else(|| PgError::internal("relation missing"))
}

fn column_acl(env: &CatalogEnv, oid: Oid, attnum: i16) -> Result<Option<Acl>> {
    env.snapshot()
        .relation(oid)
        .and_then(|r| r.columns.iter().find(|c| c.attnum == attnum))
        .map(|c| c.acl.clone())
        .ok_or_else(|| PgError::internal("column missing"))
}

fn expect_err<T>(res: Result<T>) -> Result<PgError> {
    match res {
        Ok(_) => Err(PgError::internal("expected an error")),
        Err(e) => Ok(e),
    }
}

#[test]
fn privilege_names_follow_pg_bit_order() {
    assert_eq!(priv_name(acl_mode::SELECT), "SELECT");
    assert_eq!(priv_name(acl_mode::USAGE | acl_mode::CREATE), "USAGE");
    assert_eq!(priv_name(acl_mode::CREATE_TEMP), "TEMP");
    assert_eq!(priv_name(acl_mode::ALTER_SYSTEM), "ALTER SYSTEM");
    assert_eq!(priv_name(acl_mode::MAINTAIN), "MAINTAIN");
}

#[test]
fn relation_bits_follow_pg_kind_checks() -> Result<()> {
    assert_eq!(relation_bits(PrivilegeSet::All)?, acl_mode::ALL_RELATION);
    assert_eq!(relation_bits(PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::UPDATE))?, acl_mode::SELECT | acl_mode::UPDATE);
    let err = expect_err(relation_bits(PrivilegeSet::Bits(acl_mode::USAGE)))?;
    assert_eq!(err.sqlstate.0, *b"0LP01");
    assert_eq!(err.message, "invalid privilege type USAGE for table");
    let err = expect_err(relation_bits(PrivilegeSet::Bits(acl_mode::CREATE)))?;
    assert_eq!(err.message, "invalid privilege type CREATE for relation");
    Ok(())
}

#[test]
fn sequence_rejects_insert_with_0lp01() -> Result<()> {
    let err = expect_err(requested_bits(
        PrivilegeSet::Bits(acl_mode::INSERT),
        acl_mode::ALL_SEQUENCE,
        acl_mode::ALL_SEQUENCE,
        "sequence",
    ))?;
    assert_eq!(err.sqlstate.0, *b"0LP01");
    assert_eq!(err.message, "invalid privilege type INSERT for sequence");
    Ok(())
}

#[test]
fn grant_by_non_owner_without_grant_option_is_42501() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = table_oid(&env, "t")?;
    // Role 4242 is not in the catalog, holds no privileges and is not the owner.
    let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
    let mut spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        Vec::new(),
    );
    // No GRANTED BY: the grantor is the current user (PG `ExecuteGrantStmt`, only a named
    // grantor is checked against GetUserId()). A grantor of POSTGRES here would trip the
    // "grantor must be current user" check (0LP01) before the privilege check (42501).
    spec.grantor = 4242;
    let err = expect_err(testing::run(&mut kv, &stranger, |t| t.grant_object_privileges(&spec, false)))?;
    assert_eq!(err.sqlstate.0, *b"42501");
    assert_eq!(err.message, "permission denied for table t");
    Ok(())
}

#[test]
fn revoking_table_privilege_clears_column_grants() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = table_oid(&env, "t")?;
    let col_spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        vec![1],
    );
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&col_spec, false))?;
    assert!(column_acl(&env, oid, 1)?.is_some());
    let tbl_spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        Vec::new(),
    );
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&tbl_spec, true))?;
    assert_eq!(column_acl(&env, oid, 1)?, None);
    Ok(())
}

#[test]
fn grant_select_to_public_then_revoke_to_default() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = table_oid(&env, "t")?;
    let spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        Vec::new(),
    );
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
    // Acceptance: the default ACL plus `=r/postgres`, PUBLIC item appended after the owner item.
    let mut expected = acl::acldefault(AclObject::Table, POSTGRES)?;
    expected.push(AclItem { grantee: PUBLIC, grantor: POSTGRES, privileges: acl_mode::SELECT, grant_options: 0 });
    assert_eq!(stored_acl(&env, oid)?, Some(expected));

    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, true))?;
    // Written out from then on, although it is the default.
    assert_eq!(stored_acl(&env, oid)?, Some(acl::acldefault(AclObject::Table, POSTGRES)?));
    Ok(())
}

#[test]
fn usage_on_table_is_0lp01() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = table_oid(&env, "t")?;
    let spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::USAGE),
        vec![PUBLIC],
        Vec::new(),
    );
    let err = match testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false)) {
        Ok(_) => return Err(PgError::internal("GRANT USAGE ON table must fail")),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.0, *b"0LP01");
    assert_eq!(err.message, "invalid privilege type USAGE for table");
    Ok(())
}

#[test]
fn all_tables_in_schema_covers_user_tables() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t1")).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t2")).map(|_| ()))?;
    let spec = grant_spec(
        GrantTarget::AllTablesInSchema(2200),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        Vec::new(),
    );
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
    for name in ["t1", "t2"] {
        let oid = table_oid(&env, name)?;
        assert!(stored_acl(&env, oid)?.is_some(), "{name} should carry the grant");
    }
    Ok(())
}

#[test]
fn column_grant_leaves_table_acl_alone() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = table_oid(&env, "t")?;
    let spec = grant_spec(
        GrantTarget::Object(ObjectAddress::relation(oid)),
        PrivilegeSet::Bits(acl_mode::SELECT),
        vec![PUBLIC],
        vec![1],
    );
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
    assert_eq!(stored_acl(&env, oid)?, None);
    let col = env
        .snapshot()
        .relation(oid)
        .and_then(|r| r.columns.iter().find(|c| c.attnum == 1).and_then(|c| c.acl.clone()))
        .ok_or_else(|| PgError::internal("column acl missing"))?;
    assert!(col.iter().any(|i| i.grantee == PUBLIC && i.privileges == acl_mode::SELECT));
    Ok(())
}

#[test]
fn sequence_column_privileges_select_warns_and_masks() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateSequenceSpec {
            namespace: 2200,
            name: "s_col".into(),
            owner: 10,
            persistence: Persistence::Permanent,
            options: SequenceOptions::default(),
            owned_by: None,
            if_not_exists: false,
        };
        seq_oid = t.create_sequence(&spec)?.expect("created sequence");
        Ok(())
    })?;
    let grant = |privs: PrivilegeSet, cols: Vec<i16>| GrantSpec {
        target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
        privileges: privs,
        grantees: vec![0],
        grant_option: false,
        grantor: 10,
        columns: cols,
        cascade: false,
    };
    // Non-SELECT emits WARNING 0LP01 and stores nothing when masked bits are 0.
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::UPDATE), vec![1]), false)
    })?;
    assert!(res.outcome.notices.iter().any(|n| {
        n.severity == Severity::Warning
            && n.sqlstate == SqlState(*b"0LP01")
            && n.message == "sequence \"s_col\" only supports SELECT column privileges"
    }));
    assert!(env.snapshot().sequence(seq_oid).expect("seq").column_acls.is_empty());

    // SELECT | UPDATE warns and masks to SELECT on `last_value` (attnum 1).
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::UPDATE), vec![1]), false)
    })?;
    assert!(res.outcome.notices.iter().any(|n| n.sqlstate == SqlState(*b"0LP01")));
    let stored = env.snapshot().sequence(seq_oid).expect("seq").column_acl(1).cloned().expect("col acl");
    assert!(stored.iter().any(|i| i.grantee == 0 && (i.privileges & acl_mode::SELECT) != 0 && (i.privileges & acl_mode::UPDATE) == 0));

    // Invalid column number is rejected with 42703.
    let err = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), vec![4]), false)
    })
    .unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);

    // Sequence-level REVOKE SELECT clears column-level SELECT too.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), Vec::new()), true)
    })?;
    assert!(env.snapshot().sequence(seq_oid).expect("seq").column_acl(1).is_none());
    Ok(())
}

#[test]
fn sequence_column_name_supports_system_and_state_columns() {
    assert_eq!(sequence_column_name(-6), Some("tableoid"));
    assert_eq!(sequence_column_name(-5), Some("cmax"));
    assert_eq!(sequence_column_name(-4), Some("xmax"));
    assert_eq!(sequence_column_name(-3), Some("cmin"));
    assert_eq!(sequence_column_name(-2), Some("xmin"));
    assert_eq!(sequence_column_name(-1), Some("ctid"));
    assert_eq!(sequence_column_name(1), Some("last_value"));
    assert_eq!(sequence_column_name(2), Some("log_cnt"));
    assert_eq!(sequence_column_name(3), Some("is_called"));
    assert_eq!(sequence_column_name(-7), None);
    assert_eq!(sequence_column_name(0), None);
    assert_eq!(sequence_column_name(4), None);
}

#[test]
fn sequence_system_column_grant_and_revoke() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateSequenceSpec {
            namespace: 2200,
            name: "s_syscol".into(),
            owner: 10,
            persistence: Persistence::Permanent,
            options: SequenceOptions::default(),
            owned_by: None,
            if_not_exists: false,
        };
        seq_oid = t.create_sequence(&spec)?.expect("created sequence");
        Ok(())
    })?;
    let grant = |privs: PrivilegeSet, cols: Vec<i16>| GrantSpec {
        target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
        privileges: privs,
        grantees: vec![0],
        grant_option: false,
        grantor: 10,
        columns: cols,
        cascade: false,
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), vec![-6]), false)
    })?;
    let stored = env.snapshot().sequence(seq_oid).expect("seq").column_acl(-6).cloned().expect("col acl");
    assert!(stored.iter().any(|i| i.grantee == 0 && (i.privileges & acl_mode::SELECT) != 0));

    let err = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), vec![-7]), false)
    })
    .unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);

    // Sequence-level REVOKE SELECT clears system-column ACLs too.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), Vec::new()), true)
    })?;
    assert!(env.snapshot().sequence(seq_oid).expect("seq").column_acl(-6).is_none());
    Ok(())
}
