use super::*;
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_types::IoConfig;

fn call_named(env: &CatalogEnv, name: &str, args: &[Datum]) -> Result<Datum> {
    let proc = pgarbor_types::catalog_data::procs_named(name).next().expect("builtin privilege proc");
    let io = IoConfig::default();
    let session = NullSessionInfo;
    let ctx = CatalogCallCtx { env, session: &session, io_config: &io };
    call(&ctx, proc, args)
}

fn t(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

#[test]
fn row_security_active_is_false_for_an_unknown_oid() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    for oid in [0, 999_999] {
        assert!(matches!(call_named(&env, "row_security_active", &[Datum::Oid(oid)]), Ok(Datum::Bool(false))));
    }
}

#[test]
fn parse_privs_words_and_grant_option() {
    let m = parse_privs("select, INSERT WITH GRANT OPTION", TABLE_WORDS, false).unwrap();
    assert_eq!(m.plain, acl_mode::SELECT);
    assert_eq!(m.grant, acl_mode::INSERT);
    let m = parse_privs("  update  ", TABLE_WORDS, false).unwrap();
    assert_eq!(m.plain, acl_mode::UPDATE);
    assert_eq!(m.grant, 0);
}

#[test]
fn parse_privs_rejects_unknown_and_empty() {
    let e = parse_privs("foo", TABLE_WORDS, false).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "unrecognized privilege type: \"foo\"");
    assert!(parse_privs("", TABLE_WORDS, false).is_err());
    assert!(parse_privs("SELECT,", TABLE_WORDS, false).is_err());
    // Admin option is only a role word.
    assert!(parse_privs("SELECT WITH ADMIN OPTION", TABLE_WORDS, false).is_err());
    assert!(parse_privs("USAGE WITH ADMIN OPTION", ROLE_WORDS, true).unwrap().grant != 0);
}

#[test]
fn parse_privs_alter_system_has_space() {
    let m = parse_privs("alter system, SET", PARAMETER_WORDS, false).unwrap();
    assert_eq!(m.plain, acl_mode::ALTER_SYSTEM | acl_mode::SET);
}

#[test]
fn superuser_owns_builtin_table_privileges() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(call_named(&env, "has_table_privilege", &[t("pg_class"), t("SELECT")]).unwrap(), Datum::Bool(true));
    assert_eq!(
        call_named(&env, "has_table_privilege", &[t("postgres"), t("pg_class"), t("select, insert")]).unwrap(),
        Datum::Bool(true)
    );
}

#[test]
fn unknown_privilege_word_is_22023() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let e = call_named(&env, "has_table_privilege", &[t("pg_class"), t("foo")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "unrecognized privilege type: \"foo\"");
}

#[test]
fn unknown_table_name_is_42p01_and_unknown_oid_is_null() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let e = call_named(&env, "has_table_privilege", &[t("nosuch"), t("SELECT")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
    assert_eq!(e.message, "relation \"nosuch\" does not exist");
    assert_eq!(
        call_named(&env, "has_table_privilege", &[Datum::Oid(u32::MAX), t("SELECT")]).unwrap(),
        Datum::Null
    );
}

#[test]
fn unknown_user_name_is_42704() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let e = call_named(&env, "has_table_privilege", &[t("no_such_role"), t("pg_class"), t("SELECT")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "role \"no_such_role\" does not exist");
}

#[test]
fn public_schema_usage_and_pg_has_role() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(call_named(&env, "has_schema_privilege", &[t("public"), t("USAGE")]).unwrap(), Datum::Bool(true));
    assert_eq!(
        call_named(&env, "pg_has_role", &[t("postgres"), t("pg_monitor"), t("USAGE")]).unwrap(),
        Datum::Bool(true)
    );
}

#[test]
fn sequence_check_rejects_tables() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let e = call_named(&env, "has_sequence_privilege", &[t("pg_class"), t("USAGE")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(e.message, "\"pg_class\" is not a sequence");
}

#[test]
fn column_privileges_and_unknown_column() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("pg_class"), t("relname"), t("SELECT")]).unwrap(),
        Datum::Bool(true)
    );
    let e = call_named(&env, "has_column_privilege", &[t("pg_class"), t("nosuchcol"), t("SELECT")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(e.message, "column \"nosuchcol\" of relation \"pg_class\" does not exist");
}

#[test]
fn row_security_is_false_for_relations() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(call_named(&env, "row_security_active", &[t("pg_class")]).unwrap(), Datum::Bool(false));
}

#[test]
fn parameter_privilege_superuser_only() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(
        call_named(&env, "has_parameter_privilege", &[t("work_mem"), t("SET")]).unwrap(),
        Datum::Bool(true)
    );
}

#[test]
fn sequence_column_privileges_and_any_column() -> Result<()> {
    use crate::ddl::spec::{CreateSequenceSpec, GrantSpec, GrantTarget, PrivilegeSet, SequenceOptions};
    use crate::model::{ObjectAddress, Persistence};

    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateSequenceSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "s_priv".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            persistence: Persistence::Permanent,
            options: SequenceOptions::default(),
            owned_by: None,
            if_not_exists: false,
        };
        seq_oid = t.create_sequence(&spec)?.ok_or_else(|| PgError::internal("seq missing"))?;
        t.grant_object_privileges(
            &GrantSpec {
                target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                grantees: vec![0],
                grant_option: false,
                grantor: builtin::BOOTSTRAP_SUPERUSER,
                columns: vec![1],
                cascade: false,
            },
            false,
        )
    })?;
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("last_value"), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("log_cnt"), t("SELECT")])?,
        Datum::Bool(false)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(1), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(2), t("SELECT")])?,
        Datum::Bool(false)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(4), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(0), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("tableoid"), t("SELECT")])?,
        Datum::Bool(false)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("postgres"), t("s_priv"), t("tableoid"), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(-99), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(seq_oid), Datum::Int2(-99), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("last_value"), t("UPDATE")])?,
        Datum::Bool(false)
    );
    let e = call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("nosuch"), t("SELECT")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(e.message, "column \"nosuch\" of relation \"s_priv\" does not exist");
    assert_eq!(
        call_named(&env, "has_any_column_privilege", &[t("public"), t("s_priv"), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_any_column_privilege", &[t("public"), t("s_priv"), t("UPDATE")])?,
        Datum::Bool(false)
    );
    // Sequence-level SELECT also satisfies column checks on columns without a column ACL.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &GrantSpec {
                target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                grantees: vec![0],
                grant_option: false,
                grantor: builtin::BOOTSTRAP_SUPERUSER,
                columns: Vec::new(),
                cascade: false,
            },
            false,
        )
    })?;
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("log_cnt"), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("tableoid"), t("SELECT")])?,
        Datum::Bool(true)
    );
    Ok(())
}

#[test]
fn index_system_column_privilege_is_null() -> Result<()> {
    use crate::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
    use crate::model::{Persistence, RelKind};
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped()?;
    let mut created = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let mut id = ColumnSpec::new("id", TypeId::new(23, -1));
        id.not_null = Some(None);
        let spec = CreateTableSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "t_chk".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![id],
            constraints: vec![ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
                columns: vec!["id".into()],
                include: Vec::new(),
            })],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        created = t.create_table(&spec)?;
        Ok(())
    })?;
    let table = created.ok_or_else(|| PgError::internal("table missing"))?.table;
    let idx = env.snapshot().primary_key(table).ok_or_else(|| PgError::internal("pk missing"))?.index;
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(-6), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(-1), t("SELECT")])?,
        Datum::Null
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(1), t("SELECT")])?,
        Datum::Null
    );
    Ok(())
}

#[test]
fn sequence_system_column_grant_not_in_has_any_column() -> Result<()> {
    use crate::ddl::spec::{CreateSequenceSpec, GrantSpec, GrantTarget, PrivilegeSet, SequenceOptions};
    use crate::model::{ObjectAddress, Persistence};

    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateSequenceSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "s_syscol".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            persistence: Persistence::Permanent,
            options: SequenceOptions::default(),
            owned_by: None,
            if_not_exists: false,
        };
        seq_oid = t.create_sequence(&spec)?.ok_or_else(|| PgError::internal("seq missing"))?;
        t.grant_object_privileges(
            &GrantSpec {
                target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                grantees: vec![0],
                grant_option: false,
                grantor: builtin::BOOTSTRAP_SUPERUSER,
                columns: vec![-6],
                cascade: false,
            },
            false,
        )
    })?;
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_syscol"), t("tableoid"), t("SELECT")])?,
        Datum::Bool(true)
    );
    assert_eq!(
        call_named(&env, "has_column_privilege", &[t("public"), t("s_syscol"), t("last_value"), t("SELECT")])?,
        Datum::Bool(false)
    );
    assert_eq!(
        call_named(&env, "has_any_column_privilege", &[t("public"), t("s_syscol"), t("SELECT")])?,
        Datum::Bool(false)
    );
    Ok(())
}

#[test]
fn large_object_privilege_as_of_statement_flag() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let cases = [
        ("SELECT", true),
        ("SELECT WITH GRANT OPTION", true),
        ("UPDATE", false),
        ("UPDATE WITH GRANT OPTION", true),
        ("SELECT, UPDATE", false),
        ("SELECT, UPDATE WITH GRANT OPTION", true),
    ];
    for (priv_str, expected) in cases {
        let mut seen = None;
        let _ = has_large_object_privilege(&env, &[Datum::Oid(1234), t(priv_str)], false, |oid, as_of_statement| {
            assert_eq!(oid, 1234);
            seen = Some(as_of_statement);
            Ok(Some((builtin::BOOTSTRAP_SUPERUSER, None)))
        })
        .unwrap();
        assert_eq!(seen, Some(expected), "privilege string: {priv_str}");
    }
}
