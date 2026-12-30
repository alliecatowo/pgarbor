// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

use std::io::Write;
use std::time::Duration;

use pgarbor_wire::hba::Rules;
use pgarbor_wire::tls::ClientCert;
use pgarbor_wire::{AuthPolicy, Server, ServerConfig};
use rcgen::{ExtendedKeyUsagePurpose, PKCS_ECDSA_P256_SHA256};
use rustls::version::{TLS12, TLS13};

use super::certs::{
    generate_ca, generate_intermediate_ca, issue_client_cert, issue_server_cert, make_crl_pem,
    make_current_crl_pem, make_expired_crl_pem, write_pem,
};
use super::{
    connect_tls_direct, connect_tls_upgrade, decode_rows, encode_bind, encode_execute,
    encode_parse, encode_sync, query_rows, read_until_ready, read_until_ready_or_error,
    send_frame, send_query, setup_db, startup_packet, tls_direct_rejected, tls_upgrade_rejected,
    ALPN_POSTGRESQL,
};

#[test]
fn crl_revocation_and_validation_enforcement() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv_ca = generate_ca("srv-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let cli_ca = generate_ca("clients", &PKCS_ECDSA_P256_SHA256, 2);
    let inter_ca = generate_intermediate_ca(&cli_ca, "intermediate", 3);
    let other_ca = generate_ca("other", &PKCS_ECDSA_P256_SHA256, 4);
    let replacement_ca = generate_ca("clients", &PKCS_ECDSA_P256_SHA256, 5);

    let srv = issue_server_cert(&srv_ca, "localhost", &PKCS_ECDSA_P256_SHA256, 10);
    let valid_cli = issue_client_cert(
        &cli_ca,
        Some("postgres"),
        None,
        100,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let revoked_cli = issue_client_cert(
        &cli_ca,
        Some("postgres"),
        None,
        101,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let chained_cli = issue_client_cert(
        &inter_ca,
        Some("postgres"),
        None,
        200,
        ExtendedKeyUsagePurpose::ClientAuth,
    );
    let chained_pem = format!("{}{}", chained_cli.pem, inter_ca.pem);

    let clients_crl = make_current_crl_pem(&cli_ca, &[101]);
    let inter_crl = make_current_crl_pem(&inter_ca, &[]);
    let bundle_crl = format!("{clients_crl}{inter_crl}");
    let revoked_issuer_crl = format!(
        "{}{}",
        make_current_crl_pem(&cli_ca, &[inter_ca.serial]),
        inter_crl
    );
    let other_crl = make_current_crl_pem(&other_ca, &[]);
    let replacement_crl = make_current_crl_pem(&replacement_ca, &[]);
    let expired_crl = make_expired_crl_pem(&cli_ca);
    let future_crl = make_crl_pem(
        &cli_ca,
        &[],
        (true, Duration::from_secs(86_400)),
        (true, Duration::from_secs(172_800)),
    );
    let duplicate_crl = format!("{clients_crl}{clients_crl}");
    let broken_crl = "-----BEGIN X509 CRL-----\nAQID\n-----END X509 CRL-----\n";

    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);
    let ca_path = write_pem(dir.path(), "clients.crt", &cli_ca.pem, false);
    let clients_crl_path = write_pem(dir.path(), "clients.pem", &clients_crl, false);
    let bundle_crl_path = write_pem(dir.path(), "bundle.pem", &bundle_crl, false);
    let revoked_issuer_path =
        write_pem(dir.path(), "revoked-issuer.pem", &revoked_issuer_crl, false);
    let other_crl_path = write_pem(dir.path(), "other.pem", &other_crl, false);
    let replacement_crl_path =
        write_pem(dir.path(), "replacement.pem", &replacement_crl, false);
    let expired_crl_path = write_pem(dir.path(), "expired.pem", &expired_crl, false);
    let future_crl_path = write_pem(dir.path(), "future.pem", &future_crl, false);
    let duplicate_crl_path = write_pem(dir.path(), "duplicate.pem", &duplicate_crl, false);
    let broken_crl_path = write_pem(dir.path(), "broken.pem", broken_crl, false);

    // 1. Invalid CRL files are rejected at configuration time (22023).
    for invalid in [
        dir.path().join("missing.pem"),
        ca_path.clone(),
        expired_crl_path,
        future_crl_path,
        duplicate_crl_path,
        broken_crl_path,
    ] {
        let mut cfg = ServerConfig::loopback("main");
        cfg.auth = AuthPolicy::Cert;
        let err = cfg
            .require_mutual_tls_with_crl(
                &cert_path,
                &key_path,
                "TLSv1.2",
                &ca_path,
                ClientCert::VerifyFull,
                &invalid,
            )
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023", "expected 22023 for {invalid:?}");
    }

    // 2. Full bundle CRL: accepts unrevoked leaf + chained leaf, rejects revoked serial 101.
    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Cert;
    cfg.require_mutual_tls_with_crl(
        &cert_path,
        &key_path,
        "TLSv1.2",
        &ca_path,
        ClientCert::VerifyFull,
        &bundle_crl_path,
    )
    .expect("bundle crl cfg");
    let server = Server::start(db, cfg).expect("bundle crl server");
    let addr = server.tcp_addr().expect("addr");

    for (versions, direct) in [(&[&TLS12][..], false), (&[&TLS13][..], true)] {
        let mut s = if direct {
            connect_tls_direct(
                addr,
                "localhost",
                &srv_ca.pem,
                Some((&valid_cli.pem, &valid_cli.key_pem)),
                versions,
                Some(ALPN_POSTGRESQL),
            )
        } else {
            connect_tls_upgrade(
                addr,
                "localhost",
                &srv_ca.pem,
                Some((&valid_cli.pem, &valid_cli.key_pem)),
                versions,
            )
        };
        s.write_all(&startup_packet("postgres", "postgres"))
            .expect("startup");
        s.flush().expect("flush");
        read_until_ready_or_error(&mut s).expect("valid cert accepted");
        let show = query_rows(
            &mut s,
            "SELECT current_setting('ssl_ca_file'), current_setting('ssl_crl_file')",
        );
        assert_eq!(show[0][0].as_deref(), Some(ca_path.to_str().expect("utf8")));
        assert_eq!(
            show[0][1].as_deref(),
            Some(bundle_crl_path.to_str().expect("utf8"))
        );

        assert!(if direct {
            tls_direct_rejected(
                addr,
                "localhost",
                &srv_ca.pem,
                Some((&revoked_cli.pem, &revoked_cli.key_pem)),
                versions,
                Some(ALPN_POSTGRESQL),
            )
        } else {
            tls_upgrade_rejected(
                addr,
                "localhost",
                &srv_ca.pem,
                Some((&revoked_cli.pem, &revoked_cli.key_pem)),
                versions,
            )
        });
    }

    let mut chained_s = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&chained_pem, &chained_cli.key_pem)),
        &[&TLS13],
    );
    chained_s
        .write_all(&startup_packet("postgres", "postgres"))
        .expect("chained startup");
    chained_s.flush().expect("flush");
    read_until_ready_or_error(&mut chained_s).expect("chained cert accepted under bundle crl");
    server.shutdown().expect("bundle crl shutdown");

    // 3. Missing intermediate CRL rejects chained leaf; revoked issuer CRL rejects chained leaf;
    //    rogue / same-CN replacement CRL rejects valid leaf.
    for (crl_path, cli_pem, cli_key, label) in [
        (&clients_crl_path, chained_pem.as_str(), chained_cli.key_pem.as_str(), "missing inter crl"),
        (&revoked_issuer_path, chained_pem.as_str(), chained_cli.key_pem.as_str(), "revoked issuer"),
        (&other_crl_path, valid_cli.pem.as_str(), valid_cli.key_pem.as_str(), "rogue crl"),
        (&replacement_crl_path, valid_cli.pem.as_str(), valid_cli.key_pem.as_str(), "replacement key crl"),
    ] {
        let db = setup_db(&[], false);
        let mut cfg = ServerConfig::loopback("main");
        cfg.auth = AuthPolicy::Cert;
        cfg.require_mutual_tls_with_crl(
            &cert_path,
            &key_path,
            "TLSv1.2",
            &ca_path,
            ClientCert::VerifyFull,
            crl_path,
        )
        .expect("crl cfg");
        let server = Server::start(db, cfg).expect("crl server");
        let addr = server.tcp_addr().expect("addr");
        assert!(
            tls_upgrade_rejected(addr, "localhost", &srv_ca.pem, Some((cli_pem, cli_key)), &[&TLS13]),
            "{label}: expected rejection"
        );
        server.shutdown().expect("crl shutdown");
    }

    // 4. `require_hba_tls` enforces CRL per-rule as well.
    let hba_path = dir.path().join("hba_crl.conf");
    std::fs::write(&hba_path, "hostssl all postgres 127.0.0.1/32 cert\n").expect("write hba");
    let rules = Rules::load(&hba_path).expect("load hba");
    let db = setup_db(&[], false);
    let mut hba_cfg = ServerConfig::loopback("main").with_hba(rules);
    hba_cfg
        .require_hba_tls(
            &cert_path,
            &key_path,
            "TLSv1.2",
            &ca_path,
            Some(&bundle_crl_path),
        )
        .expect("require hba tls");
    let server = Server::start(db, hba_cfg).expect("hba crl server");
    let addr = server.tcp_addr().expect("addr");

    let mut ok = connect_tls_upgrade(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&valid_cli.pem, &valid_cli.key_pem)),
        &[&TLS13],
    );
    ok.write_all(&startup_packet("postgres", "postgres"))
        .expect("startup");
    ok.flush().expect("flush");
    read_until_ready_or_error(&mut ok).expect("hba crl valid cert ok");

    assert!(tls_upgrade_rejected(
        addr,
        "localhost",
        &srv_ca.pem,
        Some((&revoked_cli.pem, &revoked_cli.key_pem)),
        &[&TLS13]
    ));
    server.shutdown().expect("hba crl shutdown");
}

#[test]
fn tls_large_frames_and_multi_statement_pipelining() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = generate_ca("pipe-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let srv = issue_server_cert(&ca, "localhost", &PKCS_ECDSA_P256_SHA256, 2);
    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);

    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Trust;
    cfg.require_tls(&cert_path, &key_path, "TLSv1.2")
        .expect("require tls");
    let server = Server::start(db, cfg).expect("server");
    let addr = server.tcp_addr().expect("addr");

    for (versions, direct) in [(&[&TLS12][..], false), (&[&TLS13][..], true)] {
        let mut s = if direct {
            connect_tls_direct(
                addr,
                "localhost",
                &ca.pem,
                None,
                versions,
                Some(ALPN_POSTGRESQL),
            )
        } else {
            connect_tls_upgrade(addr, "localhost", &ca.pem, None, versions)
        };
        s.write_all(&startup_packet("postgres", "postgres"))
            .expect("startup");
        s.flush().expect("flush");
        read_until_ready_or_error(&mut s).expect("ready");

        // 1. Large extended-protocol parameter and response payload (256 KiB across TLS records).
        let big_payload = "A".repeat(256 * 1024);
        let mut pipe = Vec::new();
        encode_parse(&mut pipe, "", "SELECT $1::text AS payload", &[]);
        encode_bind(&mut pipe, "", "", &[Some(big_payload.as_bytes())]);
        encode_execute(&mut pipe, "", 0);
        encode_sync(&mut pipe);
        s.write_all(&pipe).expect("write large extended");
        s.flush().expect("flush large extended");
        let frames = read_until_ready_or_error(&mut s).expect("large extended ok");
        let rows = decode_rows(&frames);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].as_deref(), Some(big_payload.as_str()));

        // 2. Large simple query literal (128 KiB).
        let med_payload = "Z".repeat(128 * 1024);
        let sql = format!("SELECT '{med_payload}'::text");
        let rows = query_rows(&mut s, &sql);
        assert_eq!(rows, vec![vec![Some(med_payload)]]);

        // 3. Multi-statement simple query.
        send_query(&mut s, "SELECT 1; SELECT 2; SELECT 3");
        let frames = read_until_ready_or_error(&mut s).expect("multi simple ok");
        assert_eq!(
            decode_rows(&frames),
            vec![
                vec![Some("1".into())],
                vec![Some("2".into())],
                vec![Some("3".into())],
            ]
        );
        assert_eq!(
            frames.iter().filter(|(t, _)| *t == b'C').count(),
            3,
            "expected 3 CommandComplete frames"
        );

        // 4. Multi-statement extended-protocol pipeline sent in a single flush.
        let mut batch = Vec::new();
        for (idx, val) in [(1, "10"), (2, "20"), (3, "30")] {
            let stmt = format!("s{idx}");
            let portal = format!("p{idx}");
            encode_parse(&mut batch, &stmt, "SELECT $1::int", &[]);
            encode_bind(&mut batch, &portal, &stmt, &[Some(val.as_bytes())]);
            encode_execute(&mut batch, &portal, 0);
        }
        encode_sync(&mut batch);
        s.write_all(&batch).expect("write pipeline");
        s.flush().expect("flush pipeline");
        let frames = read_until_ready_or_error(&mut s).expect("pipeline ok");
        assert_eq!(frames.iter().filter(|(t, _)| *t == b'1').count(), 3);
        assert_eq!(frames.iter().filter(|(t, _)| *t == b'2').count(), 3);
        assert_eq!(frames.iter().filter(|(t, _)| *t == b'C').count(), 3);
        assert_eq!(
            decode_rows(&frames),
            vec![
                vec![Some("10".into())],
                vec![Some("20".into())],
                vec![Some("30".into())],
            ]
        );
        assert_eq!(frames.last().map(|(t, _)| *t), Some(b'Z'));

        // 5. Error mid-session followed by recovery over the same TLS connection.
        send_query(&mut s, "SELECT FROM");
        let err_frames = read_until_ready(&mut s);
        assert!(err_frames.iter().any(|(t, _)| *t == b'E'));
        assert_eq!(err_frames.last().map(|(t, _)| *t), Some(b'Z'));
        assert_eq!(query_rows(&mut s, "SELECT 99"), vec![vec![Some("99".into())]]);

        // 6. Clean Terminate.
        send_frame(&mut s, b'X', &[]);
        s.flush().expect("flush terminate");
    }

    server.shutdown().expect("shutdown");
}
