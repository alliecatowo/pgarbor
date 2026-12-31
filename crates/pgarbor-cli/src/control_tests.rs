use super::*;

#[test]
fn request_parser_accepts_known_shapes_and_rejects_bad_json() {
    assert_eq!(parse_request(r#"{"op":"ping"}"#).map(|r| r.op), Some("ping".into()));
    assert_eq!(parse_request(r#"{"op":"listen","branch":"feature"}"#).and_then(|r| r.branch), Some("feature".into()));
    assert!(parse_request("not json").is_none());
    assert!(parse_request(r#"{"op":"ping","extra":true}"#).is_none());
}

#[test]
fn explicit_empty_branch_is_not_the_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create(dir.path().join("test.pga"), pgarbor::OpenOptions::default())
        .expect("create database");
    let listen = |request: serde_json::Value| {
        resolve_listen_branch(&db, &serde_json::from_value(request).expect("request")).map(|bound| bound.name)
    };
    assert_eq!(listen(serde_json::json!({"op":"listen"})).expect("default"), "main");
    assert!(listen(serde_json::json!({"op":"listen","branch":""})).is_err());
}

#[test]
fn response_builders_have_protocol_fields() {
    assert_eq!(success_response("127.0.0.1", 5432, true), serde_json::json!({"ok":true,"host":"127.0.0.1","port":5432,"on_demand":true}));
    assert_eq!(error_response("missing", 5), serde_json::json!({"ok":false,"error":"missing","exit":5}));
}

#[test]
fn primary_socket_dir_reads_unix_listener_from_template() {
    let mut template = ServerConfig::loopback("main");
    let cfg_without = ControlConfig {
        db_path: PathBuf::from("test.pga"),
        primary_branch: "main".into(),
        primary_branch_id: BranchId::default(),
        primary_host: "127.0.0.1".into(),
        primary_port: 5432,
        template: template.clone(),
    };
    assert_eq!(primary_socket_dir(&cfg_without), None);
    template.listen.push(pgarbor_wire::ListenAddr::Unix { dir: PathBuf::from("/tmp/pgsock"), port: 5432 });
    let cfg_with = ControlConfig { template, ..cfg_without };
    assert_eq!(primary_socket_dir(&cfg_with), Some("/tmp/pgsock".to_owned()));
}

#[test]
fn serve_info_follows_a_sql_rename_of_the_served_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("test.pga");
    let db = Database::create(&path, Default::default()).expect("create");
    let main = db.list_branches(false).expect("branches").remove(0);
    let served = crate::reports::ListenerInfo {
        branch: main.name.clone(),
        branch_id: Some(main.id.clone()),
        host: "127.0.0.1".into(),
        port: 5432,
        socket_dir: None,
        on_demand: false,
    };
    let info = crate::reports::ServeInfo {
        format: crate::serve_registry::INFO_FORMAT.into(),
        pid: std::process::id(),
        db_path: path.display().to_string(),
        db_uuid: db.engine().container().db_uuid().to_hyphenated(),
        started_unix_ms: 0,
        listeners: vec![served],
        control: None,
        branch_routing: false,
        auto_branch: false,
    };
    crate::serve_registry::write_info(&path, &info).expect("write");
    let control = ControlServer::start(
        db.clone(),
        ControlConfig {
            db_path: path.clone(),
            primary_branch: main.name.clone(),
            primary_branch_id: BranchId::parse(&main.id).expect("id"),
            primary_host: "127.0.0.1".into(),
            primary_port: 5432,
            template: ServerConfig::loopback("main"),
        },
    )
    .expect("control");
    let mut session = db.session("main", Default::default()).expect("session");
    for sql in ["SELECT pgarbor_rename_branch('main', 'trunk')", "SELECT pgarbor_create_branch('main', 'trunk')"] {
        session.simple_query(sql).expect(sql);
    }
    let read = crate::serve_registry::read_info(&path).expect("read").expect("live");
    assert_eq!(read.listeners[0].branch, "trunk");
    control.stop().expect("stop");
}

#[test]
fn bind_control_socket_refuses_non_socket_and_replaces_stale_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let reg = dir.path().join("db.serve.sock");
    std::fs::write(&reg, b"do-not-delete").expect("write");
    assert!(bind_control_socket(&reg).is_err());
    assert_eq!(std::fs::read(&reg).expect("preserved"), b"do-not-delete");

    let link = dir.path().join("link.serve.sock");
    std::os::unix::fs::symlink(&reg, &link).expect("symlink");
    assert!(bind_control_socket(&link).is_err());
    assert!(std::fs::symlink_metadata(&link).is_ok());

    let sock = dir.path().join("stale.serve.sock");
    let first = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
    drop(first);
    let rebound = bind_control_socket(&sock).expect("rebind stale");
    drop(rebound);
    let _ = crate::serve_registry::remove_socket_if_socket(&sock);
}
