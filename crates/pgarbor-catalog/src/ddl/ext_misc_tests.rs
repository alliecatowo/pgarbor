//! Tests for `ALTER EXTENSION plpgsql ADD/DROP <obj>` (CAT-EXT-08) and `SET SCHEMA` (CAT-EXT-07).
use super::*;
use crate::builtin::{self, relid};
use crate::ddl::spec::{ColumnSpec, CreateRoleSpec, CreateTableSpec, GrantSpec, GrantTarget, NoRewrite, PrivilegeSet, ViewSpec};
use crate::model::{FuncKind, FuncVolatility, Function, Persistence, RelKind, StoredExpr};
use crate::search_path::SearchPath;
use crate::snapshot::CatalogSnapshot;
use crate::testing;
use crate::vrel::{Row, ScanContext, ScanRequest};
use crate::NullSessionInfo;
use pgarbor_types::{oids, Datum, IoConfig, TypeId};

fn scan_rel(env: &CatalogEnv, oid: Oid) -> Result<Vec<Row>> {
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env, session: &session, io_config: &cfg };
    crate::vrel::scan(&ctx, oid, &ScanRequest::all())
}

fn plpgsql_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    Ok(scan_rel(env, relid::PG_EXTENSION)?
        .into_iter()
        .filter(|r| matches!(r.get(1), Some(Datum::Text(s)) if s == "plpgsql"))
        .collect())
}

#[test]
fn alter_extension_plpgsql_add_drop_table_and_reload() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: "plpgsql_member".into(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("id", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    let table = env.resolve_relation(None, "plpgsql_member")?.oid;
    let (rowtype, array) = env.snapshot().relation(table).map(|r| (r.rowtype, r.array_type)).expect("table");
    let obj = ExtObjRef::Address(ObjectAddress::relation(table));
    let members = [ObjectAddress::relation(table), ObjectAddress::type_(rowtype), ObjectAddress::type_(array)];

    let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("plpgsql", true, &obj))?;
    assert!(members.iter().all(|m| env.snapshot().extension_member_of(m) == Some(builtin::EXTENSION_PLPGSQL)));
    assert_eq!(plpgsql_rows(&env)?.len(), 1);

    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(members.iter().all(|m| reloaded.snapshot().extension_member_of(m) == Some(builtin::EXTENSION_PLPGSQL)));
    assert_eq!(plpgsql_rows(&reloaded)?.len(), 1);

    let (_, env) = testing::run(&mut kv, &reloaded, |t| t.alter_extension_member("plpgsql", false, &obj))?;
    assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_none()));
    assert_eq!(plpgsql_rows(&env)?.len(), 1);

    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(members.iter().all(|m| reloaded.snapshot().extension_member_of(m).is_none()));
    assert_eq!(plpgsql_rows(&reloaded)?.len(), 1);

    // Re-add and verify DROP EXTENSION plpgsql removes the added member table too.
    let (_, dropped) = testing::run(&mut kv, &reloaded, |t| {
        t.alter_extension_member("plpgsql", true, &obj)?;
        t.drop_extensions(false, &["plpgsql".into()], false)
    })?;
    assert!(dropped.snapshot().relation(table).is_none());
    assert!(plpgsql_rows(&dropped)?.is_empty());
    Ok(())
}

#[test]
fn alter_extension_plpgsql_set_schema_error_precedence() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (mut non_owner, mut no_create_ns, mut with_create_ns) = (0, 0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        non_owner = t.create_role(&CreateRoleSpec::new("ext_non_owner"))?;
        no_create_ns = t.create_schema("ext_no_create", builtin::BOOTSTRAP_SUPERUSER, false)?.expect("schema");
        with_create_ns = t.create_schema("ext_with_create", builtin::BOOTSTRAP_SUPERUSER, false)?.expect("schema");
        let grant = GrantSpec {
            target: GrantTarget::Object(ObjectAddress::new(ObjClass::Namespace, with_create_ns)),
            privileges: PrivilegeSet::Bits(crate::model::acl_mode::CREATE),
            grantees: vec![non_owner],
            grant_option: false,
            grantor: builtin::BOOTSTRAP_SUPERUSER,
            columns: Vec::new(),
            cascade: false,
        };
        t.grant_object_privileges(&grant, false)?;
        let tspec = CreateTableSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "plpgsql_mat_tbl".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        t.create_table(&tspec).map(|_| ())
    })?;
    let table = env.resolve_relation(None, "plpgsql_mat_tbl")?.oid;
    let table_obj = ExtObjRef::Address(ObjectAddress::relation(table));

    let check_all = |kv: &mut pgarbor_common::MemKv, env: &CatalogEnv, label: &str| -> Result<()> {
        let user_env = env.with_current_user(non_owner, &SearchPath::default())?;
        // 1. Nonexistent extension -> 42704.
        let mut txn = CatalogTxn::begin(kv, &user_env)?;
        let err = txn.alter_extension_schema("no_such_ext", "no_such_schema", &NoRewrite).expect_err("missing ext");
        assert_eq!(err.sqlstate.code(), "42704", "{label}: missing ext");
        drop(txn);
        // 2. Nonexistent schema -> 3F000 even as non-owner.
        let mut txn = CatalogTxn::begin(kv, &user_env)?;
        let err = txn.alter_extension_schema("plpgsql", "no_such_schema", &NoRewrite).expect_err("missing schema");
        assert_eq!(err.sqlstate.code(), "3F000", "{label}: missing schema");
        drop(txn);
        // 3. No CREATE privilege on target schema -> 42501 permission denied (checked before ownership).
        let mut txn = CatalogTxn::begin(kv, &user_env)?;
        let err = txn.alter_extension_schema("plpgsql", "ext_no_create", &NoRewrite).expect_err("no CREATE");
        assert_eq!(err.sqlstate.code(), "42501", "{label}: no CREATE");
        assert!(err.message.contains("permission denied for schema"), "{label}: got {}", err.message);
        drop(txn);
        // 4. Non-owner with CREATE privilege -> 42501 must be owner of extension plpgsql.
        let mut txn = CatalogTxn::begin(kv, &user_env)?;
        let err = txn.alter_extension_schema("plpgsql", "ext_with_create", &NoRewrite).expect_err("not owner");
        assert_eq!(err.sqlstate.code(), "42501", "{label}: not owner");
        assert_eq!(err.message, "must be owner of extension plpgsql", "{label}");
        drop(txn);
        // 5. Superuser same schema (pg_catalog) -> OK.
        let mut txn = CatalogTxn::begin(kv, env)?;
        txn.alter_extension_schema("plpgsql", "pg_catalog", &NoRewrite)?;
        drop(txn);
        // 6. Superuser other schema -> 0A000 does not support SET SCHEMA.
        let mut txn = CatalogTxn::begin(kv, env)?;
        let err = txn.alter_extension_schema("plpgsql", "ext_with_create", &NoRewrite).expect_err("not relocatable");
        assert_eq!(err.sqlstate.code(), "0A000", "{label}: non-relocatable");
        assert_eq!(err.message, "extension \"plpgsql\" does not support SET SCHEMA", "{label}");
        drop(txn);
        Ok(())
    };

    assert!(env.snapshot().user_extension(builtin::EXTENSION_PLPGSQL).is_none());
    check_all(&mut kv, &env, "unmaterialized")?;

    let (_, materialized) = testing::run(&mut kv, &env, |t| t.alter_extension_member("plpgsql", true, &table_obj))?;
    assert!(materialized.snapshot().user_extension(builtin::EXTENSION_PLPGSQL).is_some());
    assert_eq!(plpgsql_rows(&materialized)?.len(), 1);
    check_all(&mut kv, &materialized, "materialized")?;
    let _ = no_create_ns;
    Ok(())
}

#[test]
fn alter_extension_plpgsql_add_drop_view_and_function() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let vspec = ViewSpec {
        tablespace: None,
        namespace: builtin::PUBLIC_NAMESPACE,
        name: "plpgsql_member_view".into(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        columns: vec![ColumnSpec::new("a", TypeId::INT4)],
        query: StoredExpr::new(" SELECT 1 AS a;"),
        or_replace: false,
        materialized: false,
        access_method: None,
        populated: true,
        options: Vec::new(),
        check_option: None,
        if_not_exists: false,
    };
    let fspec = Function {
        probin: None,
        oid: 0,
        name: "plpgsql_member_fn".into(),
        namespace: builtin::PUBLIC_NAMESPACE,
        owner: builtin::BOOTSTRAP_SUPERUSER,
        kind: FuncKind::Function,
        language: builtin::LANG_SQL,
        args: Vec::new(),
        ret: oids::INT4,
        retset: false,
        volatility: FuncVolatility::Immutable,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b's',
        cost: 100.0,
        rows: 0.0,
        body: "select 1".into(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    };
    let (mut view, mut func) = (0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        view = t.create_view(&vspec)?.expect("view oid");
        func = t.create_function(&fspec, false)?;
        Ok(())
    })?;
    let (vrowtype, varray) = env.snapshot().relation(view).map(|r| (r.rowtype, r.array_type)).expect("view");
    let view_members = [ObjectAddress::relation(view), ObjectAddress::type_(vrowtype), ObjectAddress::type_(varray)];
    let func_addr = ObjectAddress::new(ObjClass::Proc, func);
    let view_obj = ExtObjRef::Address(ObjectAddress::relation(view));
    let func_obj = ExtObjRef::Address(func_addr);

    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.alter_extension_member("plpgsql", true, &view_obj)?;
        t.alter_extension_member("plpgsql", true, &func_obj)
    })?;
    for cur in [&env, &env.with_snapshot(CatalogSnapshot::load(&kv)?)] {
        assert!(view_members.iter().all(|m| cur.snapshot().extension_member_of(m) == Some(builtin::EXTENSION_PLPGSQL)));
        assert_eq!(cur.snapshot().extension_member_of(&func_addr), Some(builtin::EXTENSION_PLPGSQL));
        assert_eq!(plpgsql_rows(cur)?.len(), 1);
    }

    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.alter_extension_member("plpgsql", false, &view_obj)?;
        t.alter_extension_member("plpgsql", false, &func_obj)
    })?;
    for cur in [&env, &env.with_snapshot(CatalogSnapshot::load(&kv)?)] {
        assert!(view_members.iter().all(|m| cur.snapshot().extension_member_of(m).is_none()));
        assert!(cur.snapshot().extension_member_of(&func_addr).is_none());
        assert_eq!(plpgsql_rows(cur)?.len(), 1);
    }

    let (_, dropped) = testing::run(&mut kv, &env, |t| {
        t.alter_extension_member("plpgsql", true, &view_obj)?;
        t.alter_extension_member("plpgsql", true, &func_obj)?;
        t.drop_extensions(false, &["plpgsql".into()], false)
    })?;
    assert!(dropped.snapshot().relation(view).is_none());
    assert!(dropped.snapshot().function(func).is_none());
    assert!(plpgsql_rows(&dropped)?.is_empty());
    Ok(())
}
