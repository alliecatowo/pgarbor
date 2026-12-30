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

fn set_ver(kv: &mut pgarbor_common::MemKv, env: &CatalogEnv, oid: Oid, ver: Option<&str>) -> Result<(bool, CatalogEnv)> {
    let mut ok = false;
    let (_, env) = testing::run(kv, env, |t| {
        ok = t.set_collation_version(oid, ver.map(Into::into))?;
        Ok(())
    })?;
    Ok((ok, env))
}

#[test]
fn set_collation_version_builtin_default_c_and_missing() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    // Non-existent built-in and user OIDs return Ok(false).
    assert!(!set_ver(&mut kv, &env, FIRST_NORMAL_OID - 1, Some("1"))?.0);
    assert!(!set_ver(&mut kv, &env, FIRST_NORMAL_OID + 999, Some("1"))?.0);

    // Built-in `default` (100): materialize on first write, update in place on second write.
    let (ok, env) = set_ver(&mut kv, &env, 100, Some("9.9"))?;
    assert!(ok);
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(reloaded.collation_info(100).expect("default").version.as_deref(), Some("9.9"));
    assert_eq!(reloaded.snapshot().all_collations().iter().filter(|c| c.oid == 100).count(), 1);
    // REFRESH VERSION on `default` (100) is always rejected with XX000.
    let mut txn = CatalogTxn::begin(&mut kv, &reloaded)?;
    let err = txn.alter_collation(&QName::new(None, "default"), None).expect_err("default refresh version");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, "cannot refresh version of default collation");
    assert_eq!(err.hint.as_deref(), Some("Use ALTER DATABASE ... REFRESH COLLATION VERSION instead."));
    drop(txn);
    // Rolled-back version update on `default` leaves `cat:version` unbumped and restores prior state.
    let saved = kv.clone();
    let before_ver = crate::persist::read_version(&kv)?;
    let mut txn = CatalogTxn::begin(&mut kv, &reloaded)?;
    assert!(txn.set_collation_version(100, Some("rolled-back".into()))?);
    drop(txn);
    assert_eq!(crate::persist::read_version(&kv)?, before_ver);
    kv = saved;
    let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(after_rb.collation_info(100).expect("default").version.as_deref(), Some("9.9"));
    let (ok, env) = set_ver(&mut kv, &after_rb, 100, None)?;
    assert!(ok);
    assert_eq!(env.collation_info(100).expect("default").version, None);

    // Built-in `C` (950): setting a version causes REFRESH VERSION to fail with XX000.
    let (ok, env) = set_ver(&mut kv, &env, 950, Some("1.0"))?;
    assert!(ok);
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(reloaded.collation_info(950).expect("C").version.as_deref(), Some("1.0"));
    let mut txn = CatalogTxn::begin(&mut kv, &reloaded)?;
    let err = txn.alter_collation(&QName::new(None, "C"), None).expect_err("C refresh version");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, "invalid collation version change");
    Ok(())
}

#[test]
fn set_collation_version_builtin_icu_and_refresh() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let oid = env.collation_oid(None, "en-x-icu")?;
    let info = env.collation_info(oid).expect("en-x-icu");
    let actual = locale::actual_collation_version(info.provider, info.collate.as_deref(), info.locale.as_deref());
    assert!(actual.is_some(), "expected actual ICU collation version");

    // Rolled-back set_collation_version on an unmaterialized built-in leaves `cat:version` unbumped
    // and, on savepoint rollback, keeps it unmaterialized.
    let saved = kv.clone();
    let before_ver = crate::persist::read_version(&kv)?;
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    assert!(txn.set_collation_version(oid, Some("rolled-back".into()))?);
    drop(txn);
    assert_eq!(crate::persist::read_version(&kv)?, before_ver);
    kv = saved;
    let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(!after_rb.snapshot().data().ext.contains_key(&oid));
    assert_eq!(after_rb.collation_info(oid).expect("en-x-icu").version, actual);

    let (ok, env) = set_ver(&mut kv, &after_rb, oid, Some("0.0"))?;
    assert!(ok);
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(reloaded.collation_info(oid).expect("en-x-icu").version.as_deref(), Some("0.0"));
    assert_eq!(reloaded.snapshot().all_collations().iter().filter(|c| c.oid == oid).count(), 1);

    // Rolled-back REFRESH VERSION leaves `cat:version` unbumped and preserves the stale version.
    let saved = kv.clone();
    let before_ver = crate::persist::read_version(&kv)?;
    let mut txn = CatalogTxn::begin(&mut kv, &reloaded)?;
    txn.alter_collation(&QName::new(None, "en-x-icu"), None)?;
    drop(txn);
    assert_eq!(crate::persist::read_version(&kv)?, before_ver);
    kv = saved;
    let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(after_rb.collation_info(oid).expect("en-x-icu").version.as_deref(), Some("0.0"));

    let (_, env) = testing::run(&mut kv, &after_rb, |t| t.alter_collation(&QName::new(None, "en-x-icu"), None))?;
    assert_eq!(env.collation_info(oid).expect("en-x-icu").version, actual);
    assert_eq!(env.snapshot().all_collations().iter().filter(|c| c.oid == oid).count(), 1);
    Ok(())
}

#[test]
fn alter_extension_schema_contains_target_precedes_noop_and_nonrelocatable() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (mut self_ns, mut ext_oid) = (0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        self_ns = t.create_schema("ext_self_ns", builtin::BOOTSTRAP_SUPERUSER, false)?.expect("schema");
        ext_oid = t.new_oid()?;
        t.put_ext(ExtObject::Extension(Extension {
            oid: ext_oid,
            name: "ext_contains_ns".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            namespace: self_ns,
            relocatable: false,
            version: "1.0".into(),
            members: vec![ObjectAddress::new(ObjClass::Namespace, self_ns)],
            auto_dependents: Vec::new(),
            requires: Vec::new(),
        }))
    })?;
    // Both target == source AND !relocatable: 55000 must win over Ok(()) and 0A000.
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    let err = txn.alter_extension_schema("ext_contains_ns", "ext_self_ns", &NoRewrite).expect_err("self schema");
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains("because the extension contains the schema"), "got {}", err.message);
    drop(txn);

    // Different source schema with !relocatable: 55000 must win over 0A000.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let mut ext = t.snapshot()?.user_extension(ext_oid).cloned().expect("ext");
        ext.namespace = builtin::PUBLIC_NAMESPACE;
        t.put_ext(ExtObject::Extension(ext))
    })?;
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    let err = txn.alter_extension_schema("ext_contains_ns", "ext_self_ns", &NoRewrite).expect_err("contains schema");
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains("because the extension contains the schema"), "got {}", err.message);
    drop(txn);

    // Same source schema with relocatable == true: 55000 must still win over Ok(()).
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let mut ext = t.snapshot()?.user_extension(ext_oid).cloned().expect("ext");
        ext.namespace = self_ns;
        ext.relocatable = true;
        t.put_ext(ExtObject::Extension(ext))
    })?;
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    let err = txn.alter_extension_schema("ext_contains_ns", "ext_self_ns", &NoRewrite).expect_err("relocatable self");
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains("because the extension contains the schema"), "got {}", err.message);
    Ok(())
}
