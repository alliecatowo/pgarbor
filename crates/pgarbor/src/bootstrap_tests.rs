use super::*;

#[test]
fn stored_settings_split_on_first_equals() {
    let (name, value) = split_setting("search_path=a=b").expect("split");
    assert_eq!(name, "search_path");
    assert_eq!(value, "a=b");
    assert!(split_setting("novalue").is_err());
    assert!(split_setting("=x").is_err());
}

#[test]
fn fatal_errors_have_fatal_severity() {
    let e = fatal_err(SqlState::INVALID_AUTHORIZATION_SPECIFICATION, "role \"x\" does not exist".to_string());
    assert_eq!(e.severity, Severity::Fatal);
    assert_eq!(e.sqlstate.code(), "28000");
    assert_eq!(e.message, "role \"x\" does not exist");
}

#[test]
fn rng_seed_is_never_zero() {
    for _ in 0..16 {
        assert_ne!(rng_seed().expect("seed"), 0);
    }
}

#[test]
fn in_memory_database_is_already_bootstrapped() {
    let db = Database::in_memory().expect("in-memory database");
    assert!(!bootstrap_branch(&db, &BranchRef::name("main")).expect("bootstrap"));
}

#[test]
fn internal_attachment_checks_role_oid_in_its_catalog_snapshot() {
    let db = Database::in_memory().expect("database");
    let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
    admin.simple_query("CREATE ROLE reader").expect("create role");
    let (_, old) = read_catalog(&db, "main").expect("catalog");
    let expected = old.role_by_name("reader").expect("role").oid;
    admin.simple_query("DROP ROLE reader; CREATE ROLE reader").expect("replace role");
    let options = SessionOptions { user: "reader".into(), ..SessionOptions::default() };
    let error = match connect_internal(&db, &BranchRef::name("main"), options.clone(), expected) {
        Ok(_) => panic!("must refuse replacement role"),
        Err(error) => error,
    };
    assert_eq!(error.sqlstate.code(), "42501");
    let (_, current) = read_catalog(&db, "main").expect("catalog");
    let current = current.role_by_name("reader").expect("role").oid;
    assert_ne!(current, expected);
    assert!(connect_internal(&db, &BranchRef::name("main"), options, current).is_ok());
}

#[test]
fn connect_resolves_role_and_database() {
    let db = Database::in_memory().expect("in-memory database");
    let unknown = SessionOptions { user: "x".to_string(), ..SessionOptions::default() };
    match connect_session(&db, &BranchRef::name("main"), unknown) {
        Ok(_) => panic!("unknown role must not connect"),
        Err(e) => {
            assert_eq!(e.sqlstate.code(), "28000");
            assert_eq!(e.message, "role \"x\" does not exist");
        }
    }
    let no_db = SessionOptions { database: "nope".to_string(), ..SessionOptions::default() };
    match connect_session(&db, &BranchRef::name("main"), no_db) {
        Ok(_) => panic!("unknown database must not connect"),
        Err(e) => assert_eq!(e.sqlstate.code(), "3D000"),
    }
    let named = SessionOptions { application_name: "tests".to_string(), ..SessionOptions::default() };
    let s = connect_session(&db, &BranchRef::name("main"), named).expect("connect as postgres");
    assert_eq!(s.setting("application_name").expect("show"), "tests");
}

#[test]
fn conn_limit_and_lazy_role_graph_validation_preserved() {
    let db = Database::in_memory().expect("in-memory database");
    let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
    admin.simple_query("CREATE ROLE limited LOGIN CONNECTION LIMIT 1").expect("create role");
    admin.simple_query("CREATE ROLE other_role").expect("create other role");

    let opts = SessionOptions { user: "limited".into(), ..SessionOptions::default() };
    let s1 = connect_session(&db, &BranchRef::name("main"), opts.clone()).expect("first limited session");
    let err = match connect_session(&db, &BranchRef::name("main"), opts) {
        Ok(_) => panic!("second connection must be rejected"),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), "53300");
    drop(s1);

    // Lazy RoleGraph still rejects unauthorized startup `role`.
    let bad_role = SessionOptions {
        user: "limited".into(),
        startup_gucs: vec![("role".into(), "other_role".into())],
        ..SessionOptions::default()
    };
    let err = match connect_session(&db, &BranchRef::name("main"), bad_role) {
        Ok(_) => panic!("unauthorized startup role must fail"),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), "42501");
}

#[test]
fn login_event_trigger_fires_in_non_postgres_database() {
    let db = Database::in_memory().expect("in-memory database");
    let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
    admin.simple_query("CREATE DATABASE login_evt_db").expect("create db");
    drop(admin);

    let opts = SessionOptions { database: "login_evt_db".into(), ..SessionOptions::default() };
    let mut s = connect_session(&db, &BranchRef::name("main"), opts.clone()).expect("connect login_evt_db");
    s.simple_query("CREATE TABLE login_log(who text)").expect("create table");
    s.simple_query(
        "CREATE FUNCTION on_login_trig_fn() RETURNS event_trigger AS $$ \
         BEGIN INSERT INTO login_log (who) VALUES (SESSION_USER); END; \
         $$ LANGUAGE plpgsql",
    )
    .expect("create fn");
    s.simple_query("CREATE EVENT TRIGGER on_login_trig ON login EXECUTE FUNCTION on_login_trig_fn()")
        .expect("create event trigger");
    drop(s);

    let mut s2 = connect_session(&db, &BranchRef::name("main"), opts).expect("reconnect login_evt_db");
    let out = s2.simple_query("SELECT count(*) FROM login_log").expect("count login_log");
    assert_eq!(format!("{:?}", out[0].result.rows()), "[[Int8(1)]]");
}
