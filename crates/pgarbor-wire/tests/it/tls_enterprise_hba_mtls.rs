// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

use std::io::Write;

use pgarbor_wire::consts::SASL_SCRAM_SHA_256_PLUS;
use pgarbor_wire::hba::Rules;
use pgarbor_wire::tls::ClientCert;
use pgarbor_wire::{AuthPolicy, Server, ServerConfig};
use rcgen::{ExtendedKeyUsagePurpose, PKCS_ECDSA_P256_SHA256};
use rustls::version::TLS13;

use super::certs::{
    generate_ca, generate_intermediate_ca, issue_client_cert, issue_server_cert, write_pem,
};
use super::{
    connect_tls_direct, connect_tls_upgrade, expected_endpoint_digest, open_tcp, query_rows,
    read_until_ready_or_error, scram_authenticate, setup_db, startup_packet, tls_upgrade_rejected,
    ALPN_POSTGRESQL, TEST_PASSWORD,
};

#[test]
fn hba_first_match_hostssl_hostnossl_branch_policy_and_live_reload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv_ca = generate_ca("srv-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let cli_ca = generate_ca("clients", &PKCS_ECDSA_P256_SHA256, 2);
    let srv = issue_server_cert(&srv_ca, "localhost", &PKCS_ECDSA_P256_SHA256, 3);
    let pg_cli = issue_client_cert(
        &cli_ca,
        Some("postgres"),
        None,
        10,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let managed_cli = issue_client_cert(
        &cli_ca,
        Some("managed"),
        None,
        11,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let wrong_cn_cli = issue_client_cert(
        &cli_ca,
        Some("Postgres"),
        None,
        12,
        ExtendedKeyUsagePurpose::ClientAuth,
    );

    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);
    let ca_path = write_pem(dir.path(), "clients.crt", &cli_ca.pem, false);
    let hba_path = dir.path().join("pg_hba.conf");
    let hba_v1 = "\
hostnossl all all all reject
hostssl postgres blocked 127.0.0.0/8 reject
hostssl postgres postgres 127.0.0.1/32 cert
hostssl postgres managed 127.0.0.1/32 scram-sha-256 clientcert=verify-full
hostssl postgres trusted 127.0.0.1/32 scram-sha-256 clientcert=verify-ca
hostssl postgres all 127.0.0.1/32 scram-sha-256
";
    std::fs::write(&hba_path, hba_v1).expect("write hba v1");
    let rules_v1 = Rules::load(&hba_path).expect("load hba v1");

    // reload_hba fails when no HBA configuration is attached.
    let no_hba_cfg = ServerConfig::loopback("main");
    assert_eq!(
        no_hba_cfg
            .reload_hba(rules_v1.clone())
            .unwrap_err()
            .sqlstate
            .code(),
        "22023"
    );

    let db = setup_db(&["managed", "trusted", "ordinary", "blocked"], true);
    {
        let mut s = db.session("preview", Default::default()).expect("preview session");
        s.simple_query("CREATE TABLE branch_tag(name text); INSERT INTO branch_tag VALUES ('preview');")
            .expect("seed preview");
        s.close();
    }

    let mut cfg = ServerConfig::loopback("main").with_hba(rules_v1.clone());
    cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", Some(&ca_path))
        .expect("opt tls with ca");
    let server = Server::start(db.clone(), cfg).expect("main hba server");
    let addr = server.tcp_addr().expect("main addr");

    // Second listener bound to branch `preview`, sharing the same Rules snapshot.
    let mut preview_cfg = ServerConfig::loopback("preview").with_hba(rules_v1);
    preview_cfg
        .enable_optional_tls(&cert_path, &key_path, "TLSv1.2", Some(&ca_path))
        .expect("preview tls");
    let preview_server = Server::start(db, preview_cfg).expect("preview server");
    let preview_addr = preview_server.tcp_addr().expect("preview addr");

    // 1. Plaintext TCP rejected by hostnossl rule.
    let mut plain = open_tcp(addr);
    plain
        .write_all(&startup_packet("postgres", "postgres"))
        .expect("plain startup");
    let (code, msg) = read_until_ready_or_error(&mut plain).expect_err("hostnossl reject");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("rejects"));

    // 2. First-match reject overrides catch-all scram-sha-256 rule.
    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    s.write_all(&startup_packet("blocked", "postgres"))
        .expect("blocked startup");
    s.flush().expect("flush");
    let (code, msg) = read_until_ready_or_error(&mut s).expect_err("blocked rejected");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("rejects"));

    // 3. `cert` rule for `postgres`: valid CN works without password; missing/wrong CN fails.
    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&pg_cli.pem, &pg_cli.key_pem)),
        &[&TLS13],
    );
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("pg cert startup");
    s.flush().expect("flush");
    read_until_ready_or_error(&mut s).expect("pg cert ok");
    assert_eq!(
        query_rows(&mut s, "SELECT current_user"),
        vec![vec![Some("postgres".into())]]
    );

    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("missing cert");
    s.flush().expect("flush");
    let (code, _) = read_until_ready_or_error(&mut s).expect_err("missing cert rejected");
    assert_eq!(code.as_deref(), Some("28000"));

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&wrong_cn_cli.pem, &wrong_cn_cli.key_pem)),
        &[&TLS13],
    );
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("wrong cn");
    s.flush().expect("flush");
    let (code, _) = read_until_ready_or_error(&mut s).expect_err("wrong cn rejected");
    assert_eq!(code.as_deref(), Some("28000"));

    // 4. `managed`: scram-sha-256 + clientcert=verify-full.
    let digest = expected_endpoint_digest(&srv.der).expect("srv digest");
    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&managed_cli.pem, &managed_cli.key_pem)),
        &[&TLS13],
    );
    scram_authenticate(
        &mut s,
        "managed",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect("managed scram+verify-full ok");

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&pg_cli.pem, &pg_cli.key_pem)),
        &[&TLS13],
    );
    let (code, _) = scram_authenticate(
        &mut s,
        "managed",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect_err("managed with postgres cert must fail");
    assert_eq!(code.as_deref(), Some("28000"));

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&managed_cli.pem, &managed_cli.key_pem)),
        &[&TLS13],
    );
    let (code, _) = scram_authenticate(
        &mut s,
        "managed",
        "postgres",
        "bad-password",
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect_err("managed wrong password must fail");
    assert_eq!(code.as_deref(), Some("28P01"));

    // 5. `trusted`: scram-sha-256 + clientcert=verify-ca accepts any CA-signed CN.
    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&pg_cli.pem, &pg_cli.key_pem)),
        &[&TLS13],
    );
    scram_authenticate(
        &mut s,
        "trusted",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect("trusted verify-ca ok");

    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    let (code, _) = scram_authenticate(
        &mut s,
        "trusted",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect_err("trusted without cert must fail");
    assert_eq!(code.as_deref(), Some("28000"));

    // 6. `ordinary` hits catch-all scram rule; unmatched database `other` fails.
    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    scram_authenticate(
        &mut s,
        "ordinary",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect("ordinary ok");

    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    s.write_all(&startup_packet("ordinary", "other"))
        .expect("other db");
    s.flush().expect("flush");
    let (code, msg) = read_until_ready_or_error(&mut s).expect_err("unmatched db");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("no pg_hba.conf entry"));

    // 7. Branch listener enforces same HBA policy and serves isolated branch data.
    let mut ps = connect_tls_upgrade(preview_addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    ps.write_all(&startup_packet("blocked", "postgres"))
        .expect("preview blocked");
    ps.flush().expect("flush");
    assert_eq!(
        read_until_ready_or_error(&mut ps).expect_err("preview blocked").0.as_deref(),
        Some("28000")
    );

    let mut ps = connect_tls_direct(
        preview_addr,
        "localhost",
        &srv_ca.pem,
        Some((&pg_cli.pem, &pg_cli.key_pem)),
        &[&TLS13],
        Some(ALPN_POSTGRESQL),
    );
    ps.write_all(&startup_packet("postgres", "postgres"))
        .expect("preview cert");
    ps.flush().expect("flush");
    read_until_ready_or_error(&mut ps).expect("preview ready");
    assert_eq!(
        query_rows(&mut ps, "SELECT name FROM branch_tag"),
        vec![vec![Some("preview".into())]]
    );

    // 8. Live reload_hba takes effect immediately without restarting the server.
    let hba_v2 = "\
hostssl postgres ordinary 127.0.0.1/32 reject
hostnossl all all all trust
hostssl all all all scram-sha-256
";
    let hba_v2_path = dir.path().join("pg_hba_v2.conf");
    std::fs::write(&hba_v2_path, hba_v2).expect("write hba v2");
    let rules_v2 = Rules::load(&hba_v2_path).expect("load hba v2");
    server.config().reload_hba(rules_v2).expect("reload hba");

    // `ordinary` over TLS is now rejected.
    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    s.write_all(&startup_packet("ordinary", "postgres"))
        .expect("ordinary post reload");
    s.flush().expect("flush");
    let (code, msg) = read_until_ready_or_error(&mut s).expect_err("ordinary now rejected");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("rejects"));

    // `blocked` over TLS is now accepted with SCRAM.
    let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, None, &[&TLS13]);
    scram_authenticate(
        &mut s,
        "blocked",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect("blocked now allowed after reload");

    // Plaintext `ordinary` is now trusted by hostnossl rule.
    let mut plain2 = open_tcp(addr);
    plain2
        .write_all(&startup_packet("ordinary", "postgres"))
        .expect("plain post reload");
    read_until_ready_or_error(&mut plain2).expect("hostnossl trust ok");

    preview_server.shutdown().expect("preview shutdown");
    server.shutdown().expect("main shutdown");
}

#[test]
fn client_cert_verify_ca_verify_full_and_cert_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv_ca = generate_ca("srv-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let cli_ca = generate_ca("clients", &PKCS_ECDSA_P256_SHA256, 2);
    let inter_ca = generate_intermediate_ca(&cli_ca, "inter", 3);
    let rogue_ca = generate_ca("rogue", &PKCS_ECDSA_P256_SHA256, 4);

    let srv = issue_server_cert(&srv_ca, "localhost", &PKCS_ECDSA_P256_SHA256, 10);
    let leaf_pg = issue_client_cert(
        &cli_ca,
        Some("postgres"),
        None,
        20,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_case = issue_client_cert(
        &cli_ca,
        Some("Postgres"),
        None,
        21,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_no_cn = issue_client_cert(
        &cli_ca,
        None,
        Some("PGArbor"),
        22,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_absent = issue_client_cert(
        &cli_ca,
        Some("absent"),
        None,
        23,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_disabled = issue_client_cert(
        &cli_ca,
        Some("disabled"),
        None,
        24,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_server_only = issue_client_cert(
        &cli_ca,
        Some("postgres"),
        None,
        25,
        ExtendedKeyUsagePurpose::ServerAuth,
    );
    let leaf_rogue = issue_client_cert(
        &rogue_ca,
        Some("postgres"),
        None,
        26,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let leaf_chained = issue_client_cert(
        &inter_ca,
        Some("postgres"),
        None,
        27,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let chained_pem = format!("{}{}", leaf_chained.pem, inter_ca.pem);

    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);
    let ca_path = write_pem(dir.path(), "clients.crt", &cli_ca.pem, false);

    // Policy validation rejections.
    let mut c = ServerConfig::loopback("main");
    c.auth = AuthPolicy::Cert;
    c.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa)
        .expect("mtls");
    assert_eq!(c.validate().unwrap_err().sqlstate.code(), "22023");

    let mut c2 = ServerConfig::loopback("main");
    c2.auth = AuthPolicy::Trust;
    c2.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyFull)
        .expect("mtls");
    assert_eq!(c2.validate().unwrap_err().sqlstate.code(), "22023");

    let mut c3 = ServerConfig::loopback("main");
    c3.auth = AuthPolicy::Auto;
    c3.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyFull)
        .expect("mtls");
    assert_eq!(c3.validate().unwrap_err().sqlstate.code(), "22023");

    // 1. AuthPolicy::Cert + ClientCert::VerifyFull.
    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Cert;
    cfg.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyFull)
        .expect("cert mtls");
    let server = Server::start(db, cfg).expect("cert server");
    let addr = server.tcp_addr().expect("addr");

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_pg.pem, &leaf_pg.key_pem)),
        &[&TLS13],
    );
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("startup");
    s.flush().expect("flush");
    read_until_ready_or_error(&mut s).expect("cert auth ok");
    let rows = query_rows(
        &mut s,
        "SELECT client_dn, client_serial, issuer_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
    );
    assert_eq!(
        rows,
        vec![vec![
            Some("/CN=postgres".into()),
            Some(leaf_pg.serial_dec.clone()),
            Some("/CN=clients".into()),
        ]]
    );

    // Chained leaf signed by intermediate CA succeeds.
    let mut s = connect_tls_direct(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&chained_pem, &leaf_chained.key_pem)),
        &[&TLS13],
        Some(ALPN_POSTGRESQL),
    );
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("chained startup");
    s.flush().expect("flush");
    read_until_ready_or_error(&mut s).expect("chained ok");

    // Missing, rogue CA, and serverAuth-only client certs fail at TLS handshake.
    assert!(tls_upgrade_rejected(addr, "localhost", &srv_ca.pem, None, &[&TLS13]));
    assert!(tls_upgrade_rejected(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_rogue.pem, &leaf_rogue.key_pem)),
        &[&TLS13]
    ));
    assert!(tls_upgrade_rejected(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_server_only.pem, &leaf_server_only.key_pem)),
        &[&TLS13]
    ));

    // Case mismatch and missing CN fail with 28000.
    for pair in [
        (&leaf_case.pem, &leaf_case.key_pem),
        (&leaf_no_cn.pem, &leaf_no_cn.key_pem),
    ] {
        let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, Some((pair.0, pair.1)), &[&TLS13]);
        s.write_all(&startup_packet("postgres", "postgres"))
            .expect("startup");
        s.flush().expect("flush");
        let (code, msg) = read_until_ready_or_error(&mut s).expect_err("cn mismatch");
        assert_eq!(code.as_deref(), Some("28000"));
        assert!(msg.unwrap_or_default().contains("certificate authentication failed"));
    }

    // Valid CN for unknown role / NOLOGIN role still enforces role checks.
    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_absent.pem, &leaf_absent.key_pem)),
        &[&TLS13],
    );
    s.write_all(&startup_packet("absent", "postgres"))
        .expect("absent");
    s.flush().expect("flush");
    let (code, msg) = read_until_ready_or_error(&mut s).expect_err("absent role");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("does not exist"));

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_disabled.pem, &leaf_disabled.key_pem)),
        &[&TLS13],
    );
    s.write_all(&startup_packet("disabled", "postgres"))
        .expect("disabled");
    s.flush().expect("flush");
    let (code, msg) = read_until_ready_or_error(&mut s).expect_err("disabled role");
    assert_eq!(code.as_deref(), Some("28000"));
    assert!(msg.unwrap_or_default().contains("not permitted to log in"));

    server.shutdown().expect("cert server shutdown");

    // 2. AuthPolicy::ScramSha256 + ClientCert::VerifyCa allows any CA-signed CN with valid password.
    let digest = expected_endpoint_digest(&srv.der).expect("srv digest");
    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::ScramSha256;
    cfg.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa)
        .expect("verify-ca mtls");
    let server = Server::start(db, cfg).expect("verify-ca server");
    let addr = server.tcp_addr().expect("addr");

    for pair in [
        (&leaf_pg.pem, &leaf_pg.key_pem),
        (&leaf_case.pem, &leaf_case.key_pem),
        (&leaf_no_cn.pem, &leaf_no_cn.key_pem),
    ] {
        let mut s = connect_tls_upgrade(addr, "localhost", &srv_ca.pem, Some((pair.0, pair.1)), &[&TLS13]);
        scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            TEST_PASSWORD,
            SASL_SCRAM_SHA_256_PLUS,
            "p=tls-server-end-point,,",
            &digest,
        )
        .expect("verify-ca + scram-plus ok");
    }
    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_pg.pem, &leaf_pg.key_pem)),
        &[&TLS13],
    );
    let (code, _) = scram_authenticate(
        &mut s,
        "postgres",
        "postgres",
        "wrong-pw",
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect_err("verify-ca requires valid password");
    assert_eq!(code.as_deref(), Some("28P01"));
    assert!(tls_upgrade_rejected(addr, "localhost", &srv_ca.pem, None, &[&TLS13]));
    server.shutdown().expect("verify-ca shutdown");

    // 3. AuthPolicy::ScramSha256 + ClientCert::VerifyFull enforces exact CN AND password.
    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::ScramSha256;
    cfg.require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyFull)
        .expect("verify-full mtls");
    let server = Server::start(db, cfg).expect("verify-full server");
    let addr = server.tcp_addr().expect("addr");

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_pg.pem, &leaf_pg.key_pem)),
        &[&TLS13],
    );
    scram_authenticate(
        &mut s,
        "postgres",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect("verify-full ok");

    let mut s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&leaf_case.pem, &leaf_case.key_pem)),
        &[&TLS13],
    );
    let (code, _) = scram_authenticate(
        &mut s,
        "postgres",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &digest,
    )
    .expect_err("verify-full rejects wrong cn");
    assert_eq!(code.as_deref(), Some("28000"));
    server.shutdown().expect("verify-full shutdown");
}
