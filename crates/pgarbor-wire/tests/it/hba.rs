use pgarbor::Database;
use pgarbor_wire::client::WireClient;
use pgarbor_wire::hba::Rules;
use pgarbor_wire::{Server, ServerConfig};

fn expect_rejected(addr: std::net::SocketAddr, user: &str, context: &str) {
    let err = match WireClient::connect_tcp(addr, user, "postgres", None) {
        Ok(_) => panic!("{context}: expected connection to be rejected"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("rejects"),
        "{context}: unexpected error: {err}"
    );
}

#[test]
fn live_hba_reload_swaps_policy_atomically_and_preserves_on_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(
        &hba_path,
        "\
hostnossl postgres alice 127.0.0.1/32 trust
hostnossl all all all reject
",
    )
    .expect("write initial hba");

    let db = Database::in_memory().expect("db");
    {
        let mut s = db.session("main", Default::default()).expect("seed session");
        s.simple_query("CREATE ROLE alice LOGIN; CREATE ROLE bob LOGIN;")
            .expect("create roles");
        s.close();
    }

    // Without attached HBA rules, reload fails cleanly with 22023.
    let no_hba = ServerConfig::loopback("main");
    assert_eq!(no_hba.reload_hba_file().unwrap_err().sqlstate.code(), "22023");

    let rules_v1 = Rules::load(&hba_path).expect("load hba v1");
    let cfg = ServerConfig::loopback("main").with_hba(rules_v1);
    let server = Server::start(db, cfg).expect("start server");
    let addr = server.tcp_addr().expect("tcp addr");
    let handle = server.handle();

    // Active session opened before reload stays connected across reloads.
    let mut alice_existing =
        WireClient::connect_tcp(addr, "alice", "postgres", None).expect("alice allowed initially");
    assert!(alice_existing.simple_query("SELECT 1").expect("alice query").error.is_none());

    // `bob` is denied by initial catch-all reject rule.
    expect_rejected(addr, "bob", "bob rejected initially");

    // Rewrite HBA file to allow `bob` and deny `alice`, then live-reload via Server::reload_hba.
    std::fs::write(
        &hba_path,
        "\
hostnossl postgres bob 127.0.0.1/32 trust
hostnossl all all all reject
",
    )
    .expect("write hba v2");
    server.reload_hba().expect("reload hba v2");

    // Newly allowed rule takes effect immediately for new connections.
    let mut bob = WireClient::connect_tcp(addr, "bob", "postgres", None)
        .expect("bob allowed after reload");
    assert!(bob.simple_query("SELECT 1").expect("bob query").error.is_none());

    // Newly denied connection is refused immediately.
    expect_rejected(addr, "alice", "alice denied after reload");

    // Existing session remains unaffected.
    assert!(alice_existing.simple_query("SELECT 2").expect("existing session").error.is_none());

    // Malformed HBA reload fails without clobbering the active policy.
    std::fs::write(&hba_path, "hostnossl postgres all 999.0.0.0/8 trust\n")
        .expect("write malformed hba");
    assert_eq!(handle.reload_hba().unwrap_err().sqlstate.code(), "22023");

    // Reloading a cert rule onto a listener with no client CA also fails without clobbering.
    let cert_path = dir.path().join("cert_hba.conf");
    std::fs::write(&cert_path, "hostssl all all all cert\n").expect("write cert hba");
    let cert_rules = Rules::load(&cert_path).expect("parse cert rule");
    assert_eq!(server.config().reload_hba(cert_rules).unwrap_err().sqlstate.code(), "22023");

    // Missing HBA file reload fails without clobbering.
    std::fs::remove_file(&hba_path).expect("remove hba");
    assert_eq!(server.reload_hba().unwrap_err().sqlstate.code(), "22023");

    // Active v2 snapshot is still intact after all failed reloads.
    let mut bob2 = WireClient::connect_tcp(addr, "bob", "postgres", None)
        .expect("bob still allowed after failed reloads");
    assert!(bob2.simple_query("SELECT 3").expect("bob2 query").error.is_none());
    expect_rejected(addr, "alice", "alice still denied after failed reloads");

    server.shutdown().expect("shutdown");
}

#[test]
fn sql_pg_reload_conf_triggers_live_hba_reload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(
        &hba_path,
        "\
hostnossl postgres alice 127.0.0.1/32 trust
hostnossl all all all reject
",
    )
    .expect("write initial hba");

    let db = Database::in_memory().expect("db");
    {
        let mut s = db.session("main", Default::default()).expect("seed session");
        s.simple_query("CREATE ROLE alice SUPERUSER LOGIN; CREATE ROLE bob LOGIN;")
            .expect("create roles");
        s.close();
    }

    let rules_v1 = Rules::load(&hba_path).expect("load hba v1");
    let cfg = ServerConfig::loopback("main").with_hba(rules_v1);
    let server = Server::start(db.clone(), cfg).expect("start server");
    let handle = server.handle();
    db.on_config_reload(move || handle.reload_hba());
    let addr = server.tcp_addr().expect("tcp addr");

    let mut alice_existing =
        WireClient::connect_tcp(addr, "alice", "postgres", None).expect("alice allowed initially");
    expect_rejected(addr, "bob", "bob rejected initially");

    // Modify HBA file on disk and trigger reload via SQL SELECT pg_reload_conf().
    std::fs::write(
        &hba_path,
        "\
hostnossl postgres bob 127.0.0.1/32 trust
hostnossl all all all reject
",
    )
    .expect("write hba v2");
    let reload = alice_existing
        .simple_query("SELECT pg_reload_conf()")
        .expect("pg_reload_conf round-trip");
    assert!(reload.error.is_none(), "unexpected error: {:?}", reload.error);

    // Updated HBA rules take effect immediately on the next connection.
    let mut bob = WireClient::connect_tcp(addr, "bob", "postgres", None)
        .expect("bob allowed after SELECT pg_reload_conf()");
    assert!(bob.simple_query("SELECT 1").expect("bob query").error.is_none());
    expect_rejected(addr, "alice", "alice denied after SELECT pg_reload_conf()");

    // Existing session stays connected.
    assert!(alice_existing.simple_query("SELECT 2").expect("existing session").error.is_none());

    // Malformed HBA file makes pg_reload_conf() fail without clobbering active rules.
    std::fs::write(&hba_path, "hostnossl postgres all 999.0.0.0/8 trust\n")
        .expect("write malformed hba");
    let bad_reload = alice_existing
        .simple_query("SELECT pg_reload_conf()")
        .expect("bad pg_reload_conf round-trip");
    assert!(bad_reload.error.is_some(), "expected error on malformed pg_hba.conf");
    let mut bob2 = WireClient::connect_tcp(addr, "bob", "postgres", None)
        .expect("bob still allowed after failed SQL reload");
    assert!(bob2.simple_query("SELECT 3").expect("bob2 query").error.is_none());
    expect_rejected(addr, "alice", "alice still denied after failed SQL reload");

    server.shutdown().expect("shutdown");
    db.close().expect("close db");
}
