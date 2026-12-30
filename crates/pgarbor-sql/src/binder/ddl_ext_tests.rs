use super::*;
use crate::ir::BoundStatement;

fn bind_seclabel_err(sql: &str) -> PgError {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one(sql).expect("parses");
    let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds with deferred error").statement else {
        panic!("expected Ext SecurityLabel for: {sql}");
    };
    let ExtDdl::SecurityLabel { object: ExtObjRef::Unresolved(err), .. } = *ext else {
        panic!("expected unresolved SecurityLabel error for: {sql}");
    };
    *err
}

#[test]
fn security_label_rejects_pg_unsupported_kinds_with_42809() {
    for sql in [
        "SECURITY LABEL FOR dummy ON INDEX i IS 'lbl'",
        "SECURITY LABEL FOR dummy ON COLLATION c IS 'lbl'",
        "SECURITY LABEL FOR dummy ON CONVERSION c IS 'lbl'",
        "SECURITY LABEL FOR dummy ON EXTENSION e IS 'lbl'",
        "SECURITY LABEL FOR dummy ON FOREIGN DATA WRAPPER fdw IS 'lbl'",
        "SECURITY LABEL FOR dummy ON SERVER s IS 'lbl'",
        "SECURITY LABEL FOR dummy ON ACCESS METHOD am IS 'lbl'",
        "SECURITY LABEL FOR dummy ON STATISTICS st IS 'lbl'",
        "SECURITY LABEL FOR dummy ON TEXT SEARCH PARSER p IS 'lbl'",
    ] {
        let err = bind_seclabel_err(sql);
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE, "{sql}");
        assert_eq!(err.message, "security labels are not supported for this type of object", "{sql}");
    }
}

#[test]
fn security_label_resolves_database_and_role() {
    let bind_obj = |sql: &str| {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one(sql).expect("parses");
        let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
            panic!("expected Ext SecurityLabel for: {sql}");
        };
        let ExtDdl::SecurityLabel { object, .. } = *ext else {
            panic!("expected SecurityLabel for: {sql}");
        };
        object
    };

    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON DATABASE postgres IS 'lbl'"),
        ExtObjRef::Address(addr) if addr.class == ObjClass::Database
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON ROLE postgres IS 'lbl'"),
        ExtObjRef::Address(addr) if addr.class == ObjClass::Role
    ));

    let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON DATABASE no_such_db IS 'lbl'");
    assert_eq!(err.sqlstate, SqlState::INVALID_CATALOG_NAME);
    assert_eq!(err.message, "database \"no_such_db\" does not exist");

    let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON ROLE no_such_role IS 'lbl'");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(err.message, "role \"no_such_role\" does not exist");
}

#[test]
fn security_label_rejects_policy_and_operator_kinds_at_parse_time() {
    for sql in [
        "SECURITY LABEL FOR dummy ON POLICY p ON t IS 'lbl'",
        "SECURITY LABEL FOR dummy ON OPERATOR CLASS oc USING btree IS 'lbl'",
        "SECURITY LABEL FOR dummy ON OPERATOR FAMILY ofam USING btree IS 'lbl'",
    ] {
        let err = crate::parse_one(sql).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}");
    }
}

#[test]
fn security_label_resolves_routine_and_aggregate_refs() {
    let bind_obj = |sql: &str| {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one(sql).expect("parses");
        let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
            panic!("expected Ext SecurityLabel for: {sql}");
        };
        let ExtDdl::SecurityLabel { object, .. } = *ext else {
            panic!("expected SecurityLabel for: {sql}");
        };
        object
    };

    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON FUNCTION f(int, OUT text) IS 'lbl'"),
        ExtObjRef::Routine { keyword, func } if keyword == "FUNCTION" && func.name.name == "f"
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON PROCEDURE p(int) IS 'lbl'"),
        ExtObjRef::Routine { keyword, func } if keyword == "PROCEDURE" && func.name.name == "p"
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON ROUTINE r(text) IS 'lbl'"),
        ExtObjRef::Routine { keyword, func } if keyword == "ROUTINE" && func.name.name == "r"
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON AGGREGATE a(int) IS 'lbl'"),
        ExtObjRef::Aggregate(agg) if agg.name.name == "a"
    ));
    // Type lookup is deferred to the catalog so the provider check still precedes lookup.
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON FUNCTION f(no_such_type) IS 'lbl'"),
        ExtObjRef::Routine { keyword, func }
            if keyword == "FUNCTION"
                && func.name.name == "f"
                && func.args.as_ref().is_some_and(|a| a.len() == 1)
    ));
}

#[test]
fn security_label_resolves_language_pub_sub_event_trigger() {
    let bind_obj = |sql: &str| {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one(sql).expect("parses");
        let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
            panic!("expected Ext SecurityLabel for: {sql}");
        };
        let ExtDdl::SecurityLabel { object, .. } = *ext else {
            panic!("expected SecurityLabel for: {sql}");
        };
        object
    };

    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON LANGUAGE plpgsql IS 'x'"),
        ExtObjRef::Address(addr) if addr.class == ObjClass::Language
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON PROCEDURAL LANGUAGE plpgsql IS 'x'"),
        ExtObjRef::Address(addr) if addr.class == ObjClass::Language
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON PUBLICATION pub1 IS 'x'"),
        ExtObjRef::Publication(name) if name == "pub1"
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON SUBSCRIPTION sub1 IS 'x'"),
        ExtObjRef::Subscription(name) if name == "sub1"
    ));
    assert!(matches!(
        bind_obj("SECURITY LABEL FOR dummy ON EVENT TRIGGER et1 IS 'x'"),
        ExtObjRef::EventTrigger(name) if name == "et1"
    ));
    let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON LANGUAGE no_such_lang IS 'x'");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(err.message, "language \"no_such_lang\" does not exist");
}

#[test]
fn security_label_binds_large_object_and_defers_bad_oid() {
    assert_eq!(
        bind_seclabel_err("SECURITY LABEL FOR dummy ON LARGE OBJECT 9999999999999 IS 'x'").sqlstate,
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE
    );
    assert_eq!(
        bind_seclabel_err("SECURITY LABEL FOR dummy ON LARGE OBJECT 1.5 IS 'x'").sqlstate,
        SqlState::INVALID_TEXT_REPRESENTATION
    );
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".into() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: vec![],
        transform_null_equals: false,
    };
    assert!(matches!(
        crate::bind(&crate::parse_one("SECURITY LABEL FOR dummy ON LARGE OBJECT 1234 IS 'lbl'").expect("parses"), &ctx)
            .expect("binds")
            .statement,
        BoundStatement::Ext(ext) if matches!(*ext, ExtDdl::SecurityLabel { object: ExtObjRef::LargeObject(1234), .. })
    ));
}
