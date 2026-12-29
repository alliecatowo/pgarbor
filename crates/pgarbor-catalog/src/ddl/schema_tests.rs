use super::*;
use crate::ddl::spec::CreateRoleSpec;
use crate::env::CatalogEnv;
use crate::testing;
use pgarbor_types::Array;

#[test]
fn builtin_template_alter_materializes_persists_and_keeps_identity() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let template0_oid: Oid = 4;
    assert!(!env.snapshot().data().databases.contains_key(&template0_oid));

    let mut owner_oid = 0;
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        let mut spec = CreateRoleSpec::new("tpl_owner");
        spec.create_db = true;
        owner_oid = t.create_role(&spec)?;
        Ok(())
    })?;

    // ALTER DATABASE template0 SET search_path = public
    let (_res, env) =
        testing::run(&mut kv, &env, |t| t.set_database_config("template0", "search_path", Some("public")))?;
    // ALTER DATABASE template0 OWNER TO tpl_owner
    let (_res, env) = testing::run(&mut kv, &env, |t| t.alter_database_owner("template0", owner_oid))?;
    // ALTER DATABASE template0 CONNECTION LIMIT 5
    let (_res, env) =
        testing::run(&mut kv, &env, |t| t.alter_database_options("template0", None, Some(5), None))?;
    // UPDATE pg_database SET datacl = ...
    let acl_datum = Datum::Array(Box::new(Array::from_vec(
        1033,
        vec![Datum::text("=c/tpl_owner"), Datum::text("tpl_owner=CTc/tpl_owner")],
    )));
    let mut updated = false;
    let mut missing = true;
    let (_res, _env) = testing::run(&mut kv, &env, |t| {
        updated = t.set_database_acl(template0_oid, &acl_datum)?;
        missing = t.set_database_acl(999_999, &acl_datum)?;
        Ok(())
    })?;
    assert!(updated);
    assert!(!missing);

    // Reload from KV and verify every mutated field persisted for OID 4.
    let reloaded_snap = CatalogSnapshot::load(&kv)?;
    let env = CatalogEnv::with_default_path(reloaded_snap);
    let db = env.snapshot().database(template0_oid).expect("template0 exists after reload");
    assert!(env.snapshot().data().databases.contains_key(&template0_oid));
    assert_eq!(db.owner, owner_oid);
    assert_eq!(db.conn_limit, 5);
    assert_eq!(db.config, vec!["search_path=public".to_string()]);
    assert!(db.acl.as_ref().is_some_and(|items| {
        items.iter().any(|i| i.grantee == owner_oid && i.grantor == owner_oid && i.privileges == acl_mode::CREATE | acl_mode::CREATE_TEMP | acl_mode::CONNECT)
    }));

    // CREATE DATABASE ... TEMPLATE template0 still treats template0 as pristine (template_oid = None).
    let spec = NewDatabase {
        name: "from_tpl0",
        owner: None,
        template: Some("template0"),
        encoding: None,
        lc_collate: None,
        lc_ctype: None,
        locale: None,
        is_builtin_locale: false,
        is_icu_locale: false,
        icu_rules: None,
        locale_provider: None,
        collation_version: None,
        connection_limit: -1,
        is_template: false,
        allow_connections: true,
        tablespace: None,
        strategy: None,
        oid: None,
    };
    let mut created = None;
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        created = Some(t.create_database(&spec, None)?);
        Ok(())
    })?;
    let (new_oid, template_oid) = created.expect("create_database ran");
    assert!(new_oid >= pgarbor_common::FIRST_NORMAL_OID);
    assert_eq!(template_oid, None);

    // RENAME of materialized template0 stays denied (42501).
    let err = testing::run(&mut kv, &env, |t| t.rename_database("template0", "template0_renamed"))
        .expect_err("builtin template rename denied");
    assert_eq!(err.sqlstate.code(), "42501");

    // DROP DATABASE template0 (after IS_TEMPLATE false) returns honest 0A000 (CAT-09).
    let (_res, env) =
        testing::run(&mut kv, &env, |t| t.alter_database_options("template0", None, None, Some(false)))?;
    let err = testing::run(&mut kv, &env, |t| t.drop_database("template0").map(|_| ()))
        .expect_err("builtin template drop rejected");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("CAT-09") || err.is_unimplemented(), "got: {err:?}");
    Ok(())
}
