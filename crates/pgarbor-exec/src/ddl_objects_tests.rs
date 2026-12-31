use super::*;
use std::cell::Cell;

use pgarbor_catalog::CatalogEnv;
use pgarbor_sql::ir::BoundCreateDatabase;
use pgarbor_types::context::IoConfig;

use crate::context::{NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;

/// A transaction whose kv holds a bootstrapped catalog, plus the matching env.
fn setup() -> (MemTxn, CatalogEnv) {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
    let mut txn = MemTxn::new();
    txn.kv = kv;
    (txn, env)
}

#[test]
fn view_and_function_tags() {
    assert_eq!(view_tag(false), "CREATE VIEW");
    assert_eq!(view_tag(true), "CREATE MATERIALIZED VIEW");
    assert_eq!(function_tag(&FuncKind::Procedure), "CREATE PROCEDURE");
    assert_eq!(function_tag(&FuncKind::Function), "CREATE FUNCTION");
    assert_eq!(function_tag(&FuncKind::Window), "CREATE FUNCTION");
}

#[test]
fn create_database_is_feature_not_supported() {
    let (mut txn, env) = setup();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let d = BoundCreateDatabase {
        name: "other".to_string(),
        owner: None,
        template: None,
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
    match exec_create_database(&mut cx, &d) {
        Ok(_) => panic!("an in-memory transaction has no database trees"),
        Err(e) => assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED),
    }
}

#[test]
fn create_schema_returns_tag() {
    let (mut txn, env) = setup();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    match exec_create_schema(&mut cx, "s1", 10, false, &[]) {
        Ok(r) => assert_eq!(r.tag(), "CREATE SCHEMA"),
        Err(e) => panic!("unexpected error: {}", e.message),
    }
}

#[test]
fn create_enum_returns_tag() {
    let (mut txn, env) = setup();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    // Oid 2200 is the `public` schema of a bootstrapped catalog; 10 is the bootstrap superuser.
    let spec = CreateEnumSpec {
        namespace: 2200,
        name: "mood".to_string(),
        owner: 10,
        labels: vec!["sad".to_string(), "ok".to_string()],
    };
    match exec_create_enum(&mut cx, &spec) {
        Ok(r) => assert_eq!(r.tag(), "CREATE TYPE"),
        Err(e) => panic!("unexpected error: {}", e.message),
    }
}
