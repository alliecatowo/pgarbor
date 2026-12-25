//! Integration tests for Wave 5F: `ALTER SYSTEM` -> `postgresql.auto.conf` persistence hook.
use pgarbor::guc_system::{
    active_auto_conf_path, read_auto_conf_file, sync_auto_conf_file, write_auto_conf_atomic,
    AUTO_CONF_HEADER,
};
use pgarbor::{Database, OpenOptions, SessionOptions};

#[test]
fn alter_system_syncs_to_sidecar_auto_conf_when_present() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pgarbor.pga");
    let auto_path = dir.path().join("postgresql.auto.conf");
    write_auto_conf_atomic(&auto_path, &[]).expect("seed auto conf");

    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    assert_eq!(active_auto_conf_path(&db).as_deref(), Some(auto_path.as_path()));

    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET work_mem = '64MB'").expect("alter system set");
    let entries = read_auto_conf_file(&auto_path).expect("read auto conf");
    assert_eq!(entries, vec![("work_mem".to_string(), "64MB".to_string())]);

    s.simple_query("ALTER SYSTEM SET statement_timeout = '5s'").expect("set timeout");
    let entries = read_auto_conf_file(&auto_path).expect("read auto conf 2");
    assert!(entries.contains(&("work_mem".to_string(), "64MB".to_string())));
    assert!(entries.contains(&("statement_timeout".to_string(), "5s".to_string())));

    // Failed ALTER SYSTEM must not disturb postgresql.auto.conf.
    let err = s.simple_query("ALTER SYSTEM SET data_directory = '/nope'").unwrap_err();
    assert_eq!(err.sqlstate.code(), "55P02");
    assert_eq!(read_auto_conf_file(&auto_path).expect("unchanged"), entries);

    // RESET removes only the named entry.
    s.simple_query("ALTER SYSTEM RESET work_mem").expect("reset work_mem");
    let entries = read_auto_conf_file(&auto_path).expect("after reset");
    assert_eq!(entries, vec![("statement_timeout".to_string(), "5s".to_string())]);

    // RESET ALL leaves only the header.
    s.simple_query("ALTER SYSTEM RESET ALL").expect("reset all");
    let raw = std::fs::read_to_string(&auto_path).expect("raw");
    assert_eq!(raw, AUTO_CONF_HEADER);
    assert!(read_auto_conf_file(&auto_path).expect("empty").is_empty());

    s.close();
    db.close().expect("close");
}

#[test]
fn alter_system_keeps_single_file_pga_without_auto_conf() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("app.pga");
    let auto_path = dir.path().join("postgresql.auto.conf");

    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    assert_eq!(active_auto_conf_path(&db), None);

    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET work_mem = '32MB'").expect("alter system set");
    assert!(!auto_path.exists(), "single-file .pga must not create postgresql.auto.conf");

    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    let shown = s.simple_query("SHOW work_mem").expect("show");
    assert_eq!(shown[0].result.rows()[0][0].as_str(), Some("32MB"));

    sync_auto_conf_file(&db).expect("no-op sync");
    assert!(!auto_path.exists());

    s.close();
    db.close().expect("close");
}

#[test]
fn in_memory_db_never_activates_sidecar_auto_conf() {
    let db = Database::in_memory().expect("in memory");
    assert_eq!(active_auto_conf_path(&db), None);
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET work_mem = '16MB'").expect("set");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    let shown = s.simple_query("SHOW work_mem").expect("show");
    assert_eq!(shown[0].result.rows()[0][0].as_str(), Some("16MB"));
}
