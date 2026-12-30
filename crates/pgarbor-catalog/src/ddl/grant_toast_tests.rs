//! Tests for GRANT / REVOKE on user and system TOAST tables (`CAT-49`).
use super::*;
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::env::CatalogEnv;
use crate::model::relation::ToastTable;
use crate::search_path::ResolvedSearchPath;
use crate::testing;
use pgarbor_types::TypeId;

const POSTGRES: Oid = 10;
const PUBLIC: Oid = 0;
const TEXT_OID: Oid = 25;
const PG_REWRITE_TOAST_OID: Oid = 2838;

fn toast_table_spec(name: &str) -> CreateTableSpec {
    CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: POSTGRES,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("body", TypeId::of(TEXT_OID))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

fn grant_spec(target_oid: Oid, privileges: PrivilegeSet, grantees: Vec<Oid>, grantor: Oid, columns: Vec<i16>) -> GrantSpec {
    GrantSpec {
        target: GrantTarget::Object(ObjectAddress::relation(target_oid)),
        privileges,
        grantees,
        grant_option: false,
        grantor,
        columns,
        cascade: false,
    }
}

fn create_user_toast_table(kv: &mut pgarbor_common::MemKv, env: &CatalogEnv, name: &str) -> Result<(Oid, Oid, CatalogEnv)> {
    let mut table_oid = 0;
    let (_, env) = testing::run(kv, env, |t| {
        let created = t.create_table(&toast_table_spec(name))?.expect("created table");
        table_oid = created.table;
        t.ensure_toast(table_oid)?;
        Ok(())
    })?;
    let toast_oid = env
        .snapshot()
        .relation(table_oid)
        .and_then(|r| r.toast.as_ref())
        .map(|t| t.table)
        .expect("table has a TOAST table");
    Ok((table_oid, toast_oid, env))
}

fn has_select(acl: Option<&Acl>, grantee: Oid) -> bool {
    acl.is_some_and(|items| items.iter().any(|i| i.grantee == grantee && (i.privileges & acl_mode::SELECT) != 0))
}

#[test]
fn user_toast_grant_persist_and_revoke_cascade() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_table_oid, toast_oid, env) = create_user_toast_table(&mut kv, &env, "toasted_t")?;

    // Table-level GRANT SELECT and column-level GRANT SELECT (chunk_id = attnum 1).
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &grant_spec(toast_oid, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], POSTGRES, Vec::new()),
            false,
        )
    })?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &grant_spec(toast_oid, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], POSTGRES, vec![1]),
            false,
        )
    })?;

    // Verify both in the current snapshot and after reloading from KV.
    let reloaded = CatalogSnapshot::load(&kv)?;
    for snap in [env.snapshot(), &reloaded] {
        let rel = snap.relation(toast_oid).expect("toast relation");
        assert_eq!(rel.kind, RelKind::Toast);
        assert!(has_select(rel.acl.as_ref(), PUBLIC), "relacl should grant SELECT to PUBLIC");
        let (_, col_acl) = rel.column_acl(1).expect("chunk_id column");
        assert!(has_select(col_acl, PUBLIC), "attacl on chunk_id should grant SELECT to PUBLIC");
        let listed = snap.toast_tables().find(|r| r.oid == toast_oid).expect("toast in toast_tables()");
        assert!(has_select(listed.acl.as_ref(), PUBLIC));
    }

    // Table-level REVOKE SELECT cascades to clear column-level ACL on chunk_id (PG 18.7).
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &grant_spec(toast_oid, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], POSTGRES, Vec::new()),
            true,
        )
    })?;
    let reloaded = CatalogSnapshot::load(&kv)?;
    for snap in [env.snapshot(), &reloaded] {
        let rel = snap.relation(toast_oid).expect("toast relation");
        assert!(!has_select(rel.acl.as_ref(), PUBLIC), "relacl should no longer grant SELECT");
        let (_, col_acl) = rel.column_acl(1).expect("chunk_id column");
        assert!(col_acl.is_none(), "chunk_id attacl should be cleared by table-level REVOKE");
    }
    Ok(())
}

#[test]
fn system_toast_grant_persists_across_reload() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    assert_eq!(
        env.snapshot().relation(PG_REWRITE_TOAST_OID).map(|r| r.name.as_str()),
        Some("pg_toast_2618")
    );

    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &grant_spec(PG_REWRITE_TOAST_OID, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], POSTGRES, Vec::new()),
            false,
        )
    })?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.grant_object_privileges(
            &grant_spec(PG_REWRITE_TOAST_OID, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], POSTGRES, vec![1]),
            false,
        )
    })?;

    let reloaded = CatalogSnapshot::load(&kv)?;
    for snap in [env.snapshot(), &reloaded] {
        let rel = snap.relation(PG_REWRITE_TOAST_OID).expect("system toast relation");
        assert!(has_select(rel.acl.as_ref(), PUBLIC), "system toast relacl should persist");
        let (_, col_acl) = rel.column_acl(1).expect("chunk_id column");
        assert!(has_select(col_acl, PUBLIC), "system toast chunk_id attacl should persist");
        let listed = snap
            .toast_tables()
            .find(|r| r.oid == PG_REWRITE_TOAST_OID)
            .expect("system toast in toast_tables()");
        assert!(has_select(listed.acl.as_ref(), PUBLIC), "toast_tables() should reflect regranted system toast");
    }
    Ok(())
}

#[test]
fn toast_grant_by_non_owner_is_denied() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_table_oid, toast_oid, env) = create_user_toast_table(&mut kv, &env, "priv_toast")?;
    let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
    let spec = grant_spec(toast_oid, PrivilegeSet::Bits(acl_mode::SELECT), vec![PUBLIC], 4242, Vec::new());
    let err = testing::run(&mut kv, &stranger, |t| t.grant_object_privileges(&spec, false)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    Ok(())
}

#[test]
fn toast_table_deserializes_legacy_json_without_acls() -> Result<()> {
    let json = r#"{"table":12345,"index":12346}"#;
    let toast: ToastTable = serde_json::from_str(json).expect("legacy ToastTable JSON should deserialize");
    assert_eq!(toast.table, 12345);
    assert_eq!(toast.index, 12346);
    assert_eq!(toast.table_filenode, 0);
    assert_eq!(toast.index_filenode, 0);
    assert_eq!(toast.name, None);
    assert_eq!(toast.index_name, None);
    assert_eq!(toast.acl, None);
    assert!(toast.column_acls.is_empty());
    Ok(())
}
