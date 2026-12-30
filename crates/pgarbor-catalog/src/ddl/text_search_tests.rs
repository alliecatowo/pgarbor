//! Tests for altering built-in text search configurations, dictionaries, parsers, and templates
//! (`CAT-EXT-TS`): materialization under original OID, deduplicated catalog scans, privilege
//! ordering, persistence reload, and rollback safety.
use super::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::ddl::spec::{CreateRoleSpec, GrantSpec, GrantTarget, PrivilegeSet};
use crate::model::acl_mode;
use crate::search_path::SearchPath;
use crate::snapshot::CatalogSnapshot;
use crate::testing;

fn setup_roles_and_schemas(
    kv: &mut pgarbor_common::MemKv,
    env: &CatalogEnv,
) -> Result<(Oid, Oid, Oid, CatalogEnv)> {
    let (mut non_super, mut no_create_ns, mut with_create_ns) = (0, 0, 0);
    let (_, env) = testing::run(kv, env, |t| {
        non_super = t.create_role(&CreateRoleSpec::new("ts_non_super"))?;
        no_create_ns = t.create_schema("ts_no_create", BOOTSTRAP_SUPERUSER, false)?.expect("ns");
        with_create_ns = t.create_schema("ts_with_create", BOOTSTRAP_SUPERUSER, false)?.expect("ns");
        let grant = GrantSpec {
            target: GrantTarget::Object(ObjectAddress::new(ObjClass::Namespace, with_create_ns)),
            privileges: PrivilegeSet::Bits(acl_mode::CREATE | acl_mode::USAGE),
            grantees: vec![non_super],
            grant_option: false,
            grantor: BOOTSTRAP_SUPERUSER,
            columns: Vec::new(),
            cascade: false,
        };
        t.grant_object_privileges(&grant, false)
    })?;
    Ok((non_super, no_create_ns, with_create_ns, env))
}

#[test]
fn alter_builtin_ts_config_mapping_rename_schema_owner_and_rollback() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (non_super, _, dest_ns, env) = setup_roles_and_schemas(&mut kv, &env)?;
    let english = QName::new(Some("pg_catalog".into()), "english");
    let orig = env.lookup_ts_config(&english)?.expect("english");
    let oid = orig.oid;
    let user_env = env.with_current_user(non_super, &SearchPath::default())?;

    // Non-superuser is rejected with 42501 on mapping changes and generic ALTER.
    let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
    let e = txn
        .map_ts_config(&english, &["email".into()], &TsMapping::Drop { if_exists: false })
        .expect_err("non-super map");
    assert_eq!(e.sqlstate.code(), "42501");
    drop(txn);

    let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
    let e = txn.alter_ts_config(&english, &AlterExt::Rename("eng_x".into())).expect_err("non-super rename");
    assert_eq!(e.sqlstate.code(), "42501");
    drop(txn);

    // Aborted mapping change leaves `cat:version` unbumped and savepoint rollback keeps it unmaterialized.
    let saved = kv.clone();
    let before_ver = crate::persist::read_version(&kv)?;
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    txn.map_ts_config(&english, &["email".into()], &TsMapping::Drop { if_exists: false })?;
    drop(txn);
    assert_eq!(crate::persist::read_version(&kv)?, before_ver);
    kv = saved;
    let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(!after_rb.snapshot().data().ext.contains_key(&oid));
    assert!(after_rb.ts_config_by_oid(oid).expect("english").mappings.contains_key(&4));

    // Superuser drops a mapping, renames, moves to dest_ns, and changes owner.
    let (_, env) = testing::run(&mut kv, &after_rb, |t| {
        t.map_ts_config(&english, &["email".into()], &TsMapping::Drop { if_exists: false })?;
        t.alter_ts_config(&english, &AlterExt::Rename("eng_renamed".into()))?;
        let renamed = QName::new(Some("pg_catalog".into()), "eng_renamed");
        t.alter_ts_config(&renamed, &AlterExt::SetSchema("ts_with_create".into()))?;
        let moved = QName::new(Some("ts_with_create".into()), "eng_renamed");
        t.alter_ts_config(&moved, &AlterExt::Owner(non_super))
    })?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(reloaded.ts_configs().filter(|c| c.oid == oid).count(), 1);
    assert!(reloaded.ts_config_in_namespace(PG_CATALOG_NAMESPACE, "english").is_none());
    let cur = reloaded.ts_config_in_namespace(dest_ns, "eng_renamed").expect("moved config");
    assert_eq!((cur.oid, cur.owner), (oid, non_super));
    assert!(!cur.mappings.contains_key(&4));

    // After ownership transfer, the new owner can add a mapping back.
    let user_env = reloaded.with_current_user(non_super, &SearchPath::default())?;
    let moved = QName::new(Some("ts_with_create".into()), "eng_renamed");
    let (_, env) = testing::run(&mut kv, &user_env, |t| {
        t.map_ts_config(
            &moved,
            &["email".into()],
            &TsMapping::Set { overwrite: false, dictionaries: vec![QName::new(Some("pg_catalog".into()), "simple")] },
        )
    })?;
    assert!(env.ts_config_by_oid(oid).expect("moved").mappings.contains_key(&4));
    assert_eq!(env.ts_configs().filter(|c| c.oid == oid).count(), 1);
    Ok(())
}

#[test]
fn alter_builtin_ts_dict_options_rename_schema_owner_and_rollback() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (non_super, _, dest_ns, env) = setup_roles_and_schemas(&mut kv, &env)?;
    let en_stem = QName::new(Some("pg_catalog".into()), "english_stem");
    let orig = env.resolve_ts_dict(&en_stem)?;
    let oid = orig.oid;
    let user_env = env.with_current_user(non_super, &SearchPath::default())?;

    // Non-superuser is rejected with 42501.
    let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
    let e = txn
        .alter_ts_dict_options(&en_stem, &[("stopwords".into(), None)])
        .expect_err("non-super dict options");
    assert_eq!(e.sqlstate.code(), "42501");
    drop(txn);

    let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
    let e = txn.alter_ts_dict(&en_stem, &AlterExt::Rename("en_s2".into())).expect_err("non-super dict rename");
    assert_eq!(e.sqlstate.code(), "42501");
    drop(txn);

    // Aborted option change leaves `cat:version` unbumped and savepoint rollback keeps original builtin options.
    let saved = kv.clone();
    let before_ver = crate::persist::read_version(&kv)?;
    let mut txn = CatalogTxn::begin(&mut kv, &env)?;
    txn.alter_ts_dict_options(&en_stem, &[("stopwords".into(), None)])?;
    drop(txn);
    assert_eq!(crate::persist::read_version(&kv)?, before_ver);
    kv = saved;
    let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(!after_rb.snapshot().data().ext.contains_key(&oid));
    assert_eq!(after_rb.ts_dict_by_oid(oid).expect("dict").options, orig.options);

    // Superuser removes stopwords option, renames, moves, and transfers owner.
    let (_, env) = testing::run(&mut kv, &after_rb, |t| {
        t.alter_ts_dict_options(&en_stem, &[("stopwords".into(), None)])?;
        t.alter_ts_dict(&en_stem, &AlterExt::Rename("en_stem_moved".into()))?;
        let renamed = QName::new(Some("pg_catalog".into()), "en_stem_moved");
        t.alter_ts_dict(&renamed, &AlterExt::SetSchema("ts_with_create".into()))?;
        let moved = QName::new(Some("ts_with_create".into()), "en_stem_moved");
        t.alter_ts_dict(&moved, &AlterExt::Owner(non_super))
    })?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(reloaded.ts_dicts().filter(|d| d.oid == oid).count(), 1);
    assert!(reloaded.ts_dict_in_namespace(PG_CATALOG_NAMESPACE, "english_stem").is_none());
    let cur = reloaded.ts_dict_in_namespace(dest_ns, "en_stem_moved").expect("moved dict");
    assert_eq!((cur.oid, cur.owner), (oid, non_super));
    assert_eq!(cur.options.as_deref(), Some("language = 'english'"));
    Ok(())
}

#[test]
fn alter_builtin_ts_parser_and_template_privileges_and_rollback() -> Result<()> {
    for (template, orig_name, new_name) in [
        (false, "default", "def_parser"),
        (true, "simple", "simp_template"),
    ] {
        let (mut kv, env) = testing::bootstrapped()?;
        let (non_super, _, dest_ns, env) = setup_roles_and_schemas(&mut kv, &env)?;
        let user_env = env.with_current_user(non_super, &SearchPath::default())?;
        let qname = QName::new(Some("pg_catalog".into()), orig_name);
        let oid = if template {
            env.lookup_ts_template(&qname)?.expect("template").oid
        } else {
            env.lookup_ts_parser(&qname)?.expect("parser").oid
        };

        let saved = kv.clone();
        // Non-superuser SET SCHEMA: 1) missing schema -> 3F000.
        let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
        let e = txn
            .alter_ts_support(template, &qname, &AlterExt::SetSchema("ts_missing_ns".into()))
            .expect_err("missing schema");
        assert_eq!(e.sqlstate.code(), "3F000");
        drop(txn);

        // 2) No CREATE on target schema -> 42501 permission denied (BEFORE superuser_only).
        let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
        let e = txn
            .alter_ts_support(template, &qname, &AlterExt::SetSchema("ts_no_create".into()))
            .expect_err("no CREATE");
        assert_eq!(e.sqlstate.code(), "42501");
        assert!(e.message.contains("permission denied for schema ts_no_create"), "got {}", e.message);
        drop(txn);

        // 3) With CREATE on target schema -> 42501 must be superuser to set schema of ...
        let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
        let e = txn
            .alter_ts_support(template, &qname, &AlterExt::SetSchema("ts_with_create".into()))
            .expect_err("must be superuser set schema");
        assert_eq!(e.sqlstate.code(), "42501");
        assert!(e.message.starts_with("must be superuser to set schema of "), "got {}", e.message);
        drop(txn);

        // 4) Non-superuser RENAME -> 42501 must be superuser to rename ...
        let mut txn = CatalogTxn::begin(&mut kv, &user_env)?;
        let e = txn
            .alter_ts_support(template, &qname, &AlterExt::Rename(new_name.into()))
            .expect_err("must be superuser rename");
        assert_eq!(e.sqlstate.code(), "42501");
        assert!(e.message.starts_with("must be superuser to rename "), "got {}", e.message);
        drop(txn);

        // All non-superuser rejections above must not have written any rows.
        assert_eq!(kv.map, saved.map);
        // Aborted superuser rename leaves `cat:version` unbumped and savepoint rollback keeps it unmaterialized.
        let before_ver = crate::persist::read_version(&kv)?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        txn.alter_ts_support(template, &qname, &AlterExt::Rename(new_name.into()))?;
        drop(txn);
        assert_eq!(crate::persist::read_version(&kv)?, before_ver);
        kv = saved;
        let after_rb = env.with_snapshot(CatalogSnapshot::load(&kv)?);
        assert!(!after_rb.snapshot().data().ext.contains_key(&oid));

        // Superuser renames and moves to dest_ns; no duplicates, old name gone, survives reload.
        let (_, moved_env) = testing::run(&mut kv, &after_rb, |t| {
            t.alter_ts_support(template, &qname, &AlterExt::Rename(new_name.into()))?;
            let renamed = QName::new(Some("pg_catalog".into()), new_name);
            t.alter_ts_support(template, &renamed, &AlterExt::SetSchema("ts_with_create".into()))
        })?;
        let reloaded = moved_env.with_snapshot(CatalogSnapshot::load(&kv)?);
        if template {
            assert_eq!(reloaded.ts_templates().filter(|t| t.oid == oid).count(), 1);
            assert!(reloaded.ts_template_in_namespace(PG_CATALOG_NAMESPACE, orig_name).is_none());
            let cur = reloaded.ts_template_in_namespace(dest_ns, new_name).expect("moved template");
            assert_eq!(cur.oid, oid);
        } else {
            assert_eq!(reloaded.ts_parsers().filter(|p| p.oid == oid).count(), 1);
            assert!(reloaded.ts_parser_in_namespace(PG_CATALOG_NAMESPACE, orig_name).is_none());
            let cur = reloaded.ts_parser_in_namespace(dest_ns, new_name).expect("moved parser");
            assert_eq!(cur.oid, oid);
            // Default parser still works under its new name and schema.
            assert!(reloaded.runs_default_parser(oid));
        }

        // Same-schema move by superuser on materialized object is a no-op.
        let moved = QName::new(Some("ts_with_create".into()), new_name);
        let (_, _) = testing::run(&mut kv, &reloaded, |t| {
            t.alter_ts_support(template, &moved, &AlterExt::SetSchema("ts_with_create".into()))
        })?;
    }
    Ok(())
}
