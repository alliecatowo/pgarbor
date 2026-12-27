//! Integration tests for wave 4G: `ALTER SYSTEM`, `postgresql.auto.conf`, and `pg_reload_conf()`.
use pgarbor::guc_system::{
    alter_system_in_db, format_auto_conf, parse_auto_conf_entries, read_auto_conf_file,
    reload_database_config, validate_alter_system_param, write_auto_conf_atomic, AlterSystemOp,
    SystemConfigState, AUTO_CONF_HEADER,
};
use pgarbor::{Database, OpenOptions, SessionOptions};

#[test]
fn auto_conf_format_escape_and_atomic_file_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("postgresql.auto.conf");
    let entries = vec![
        ("work_mem".to_string(), "32MB".to_string()),
        ("application_name".to_string(), "app's\\name\nline2".to_string()),
    ];
    write_auto_conf_atomic(&path, &entries).expect("write");
    let raw = std::fs::read_to_string(&path).expect("read");
    assert!(raw.starts_with(AUTO_CONF_HEADER));
    let parsed = read_auto_conf_file(&path).expect("parse");
    assert_eq!(parsed, entries);
    assert_eq!(parse_auto_conf_entries(&format_auto_conf(&entries)).expect("rep"), entries);
}

#[test]
fn alter_system_in_db_persists_and_reloads_live() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pgarbor.pga");
    let auto_path = dir.path().join("postgresql.auto.conf");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");

    alter_system_in_db(
        &db,
        Some(&auto_path),
        AlterSystemOp::Set { name: "work_mem".into(), values: vec!["64MB".into()] },
    )
    .expect("set work_mem");
    let entries = read_auto_conf_file(&auto_path).expect("read auto conf");
    assert_eq!(entries, vec![("work_mem".to_string(), "64MB".to_string())]);

    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let before = s.simple_query("SHOW work_mem").expect("show before");
    assert_eq!(before[0].result.rows()[0][0].as_str(), Some("4MB"));

    reload_database_config(&db, Some(&auto_path)).expect("reload");
    let after = s.simple_query("SHOW work_mem").expect("show after");
    assert_eq!(after[0].result.rows()[0][0].as_str(), Some("64MB"));

    alter_system_in_db(&db, Some(&auto_path), AlterSystemOp::Reset { name: "work_mem".into() })
        .expect("reset work_mem");
    reload_database_config(&db, Some(&auto_path)).expect("reload after reset");
    let reset = s.simple_query("SHOW work_mem").expect("show reset");
    assert_eq!(reset[0].result.rows()[0][0].as_str(), Some("4MB"));

    alter_system_in_db(
        &db,
        Some(&auto_path),
        AlterSystemOp::Set { name: "statement_timeout".into(), values: vec!["5s".into()] },
    )
    .expect("set statement_timeout");
    alter_system_in_db(&db, Some(&auto_path), AlterSystemOp::ResetAll).expect("reset all");
    assert!(read_auto_conf_file(&auto_path).expect("read empty").is_empty());

    s.close();
    db.close().expect("close");
}

#[test]
fn alter_system_sql_and_pg_reload_conf_end_to_end() {
    let db = Database::in_memory().expect("db");
    let mut s = db.session("main", SessionOptions::default()).expect("session");

    s.simple_query("ALTER SYSTEM SET work_mem = '16MB'").expect("alter system set");
    let t1 = s.simple_query("SELECT pg_conf_load_time()").expect("t1");
    assert_eq!(t1[0].result.rows().len(), 1);

    let reloaded = s.simple_query("SELECT pg_reload_conf()").expect("reload");
    assert_eq!(reloaded[0].result.rows()[0][0].as_bool(), Some(true));

    let shown = s.simple_query("SHOW work_mem").expect("show");
    assert_eq!(shown[0].result.rows()[0][0].as_str(), Some("16MB"));

    s.simple_query("ALTER SYSTEM RESET work_mem").expect("reset");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    let after = s.simple_query("SHOW work_mem").expect("show");
    assert_eq!(after[0].result.rows()[0][0].as_str(), Some("4MB"));
}

#[test]
fn alter_system_rejects_internal_and_tracks_pending_restart() {
    assert_eq!(validate_alter_system_param("server_version").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("data_directory").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("config_file").unwrap_err().sqlstate.code(), "55P02");
    assert_eq!(validate_alter_system_param("hba_file").unwrap_err().sqlstate.code(), "55P02");

    let state = SystemConfigState::new(
        vec![("work_mem".into(), "4MB".into()), ("max_connections".into(), "100".into())],
        vec![],
        vec![("search_path".into(), "public".into())],
    );
    state
        .alter_system(AlterSystemOp::Set { name: "max_connections".into(), values: vec!["250".into()] })
        .expect("set postmaster");
    let report = state
        .reload(vec![("work_mem".into(), "8MB".into())], state.auto_conf())
        .expect("reload");
    assert!(report.applied.iter().any(|(k, v)| k == "work_mem" && v == "8MB"));
    assert!(report.pending_restart.iter().any(|(k, v)| k == "max_connections" && v == "250"));
    assert!(state.is_restart_pending("max_connections"));
    let eff = state.effective();
    assert!(eff.iter().any(|(k, v)| k == "search_path" && v == "public"));
}

#[test]
fn non_superuser_cannot_run_alter_system_or_reload() {
    let db = Database::in_memory().expect("db");
    let mut su = db.session("main", SessionOptions::default()).expect("su");
    su.simple_query("CREATE ROLE unpriv LOGIN").expect("create role");
    su.close();

    let mut s = db
        .session("main", SessionOptions { user: "unpriv".into(), ..SessionOptions::default() })
        .expect("unpriv session");
    let err = s.simple_query("ALTER SYSTEM SET work_mem = '8MB'").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
    let err2 = s.simple_query("SELECT pg_reload_conf()").unwrap_err();
    assert_eq!(err2.sqlstate.code(), "42501");
}
