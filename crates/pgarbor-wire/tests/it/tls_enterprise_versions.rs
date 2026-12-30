// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use pgarbor_wire::consts::{
    GSSENC_REQUEST_CODE, SASL_SCRAM_SHA_256, SASL_SCRAM_SHA_256_PLUS, SSL_REQUEST_CODE,
};
use pgarbor_wire::{AuthPolicy, Server, ServerConfig};
use rcgen::{PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_ED25519};
use rustls::version::{TLS12, TLS13};

use super::certs::{
    generate_ca, generate_openssl_rsa_cert, generate_self_signed_server_cert, issue_server_cert,
    write_pem,
};
use super::{
    complete_tls_client, connect_tls_direct, connect_tls_upgrade, expected_endpoint_digest,
    make_client_config, open_tcp, query_rows, read_until_ready_or_error, scram_authenticate,
    send_gssenc_request, send_query, send_ssl_request, setup_db, startup_packet,
    tls_direct_rejected, tls_upgrade_rejected, ALPN_POSTGRESQL, TEST_PASSWORD,
};

#[test]
fn tls_versions_upgrade_and_direct_alpn_and_gssenc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = generate_ca("pgarbor-ver-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let srv = issue_server_cert(&ca, "localhost", &PKCS_ECDSA_P256_SHA256, 2);
    let other_ca = generate_ca("pgarbor-other-ca", &PKCS_ECDSA_P256_SHA256, 3);
    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);
    let wrong_key_path = write_pem(dir.path(), "wrong.key", &other_ca.key.serialize_pem(), true);

    // Config validation edge cases.
    let mut bad = ServerConfig::loopback("main");
    assert_eq!(
        bad.require_tls(&cert_path, &key_path, "TLSv1.1")
            .unwrap_err()
            .sqlstate
            .code(),
        "22023"
    );
    assert_eq!(
        bad.require_tls(&dir.path().join("missing.crt"), &key_path, "TLSv1.2")
            .unwrap_err()
            .sqlstate
            .code(),
        "22023"
    );
    assert_eq!(
        bad.require_tls(&cert_path, &wrong_key_path, "TLSv1.2")
            .unwrap_err()
            .sqlstate
            .code(),
        "22023"
    );
    let mut unix_cfg = ServerConfig::loopback("main").with_unix(dir.path(), 65430);
    unix_cfg
        .require_tls(&cert_path, &key_path, "TLSv1.2")
        .expect("tls cfg");
    assert_eq!(unix_cfg.validate().unwrap_err().sqlstate.code(), "22023");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open_key = dir.path().join("open.key");
        std::fs::write(&open_key, &srv.key_pem).expect("write open key");
        std::fs::set_permissions(&open_key, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644");
        assert_eq!(
            ServerConfig::loopback("main")
                .require_tls(&cert_path, &open_key, "TLSv1.2")
                .unwrap_err()
                .sqlstate
                .code(),
            "22023"
        );
    }

    // 1. Server minimum TLSv1.2: accepts TLSv1.2 & TLSv1.3 via upgrade and direct ALPN.
    for minimum in ["TLSv1.2", "TLSv1.3"] {
        let db = setup_db(&[], false);
        let mut cfg = ServerConfig::loopback("main");
        cfg.auth = AuthPolicy::Trust;
        cfg.require_tls(&cert_path, &key_path, minimum)
            .expect("require tls");
        let server = Server::start(db, cfg).expect("server start");
        let addr = server.tcp_addr().expect("addr");
        assert!(server.url("postgres", "postgres").contains("sslmode=verify-full"));

        // Plaintext TCP is refused under Required.
        let mut plain = open_tcp(addr);
        plain
            .write_all(&startup_packet("postgres", "postgres"))
            .expect("plain startup");
        let mut probe = [0u8; 8];
        assert!(matches!(plain.read(&mut probe), Ok(0) | Err(_)));

        // Wrong server hostname fails client verification.
        assert!(tls_upgrade_rejected(
            addr,
            "wrong.example",
            &ca.pem,
            None,
            &[&TLS13]
        ));

        // Direct TLS without ALPN or with wrong ALPN is rejected.
        assert!(tls_direct_rejected(addr, "localhost", &ca.pem, None, &[&TLS13], None));
        assert!(tls_direct_rejected(
            addr,
            "localhost",
            &ca.pem,
            None,
            &[&TLS13],
            Some(b"h2")
        ));

        // TLSv1.2 client check.
        if minimum == "TLSv1.3" {
            assert!(tls_upgrade_rejected(addr, "localhost", &ca.pem, None, &[&TLS12]));
            assert!(tls_direct_rejected(
                addr,
                "localhost",
                &ca.pem,
                None,
                &[&TLS12],
                Some(ALPN_POSTGRESQL)
            ));
        } else {
            for direct in [false, true] {
                let mut stream = if direct {
                    connect_tls_direct(
                        addr,
                        "127.0.0.1",
                        &ca.pem,
                        None,
                        &[&TLS12],
                        Some(ALPN_POSTGRESQL),
                    )
                } else {
                    connect_tls_upgrade(addr, "localhost", &ca.pem, None, &[&TLS12])
                };
                stream
                    .write_all(&startup_packet("postgres", "postgres"))
                    .expect("startup");
                stream.flush().expect("flush");
                read_until_ready_or_error(&mut stream).expect("ready");
                let rows = query_rows(
                    &mut stream,
                    "SELECT ssl, version, bits >= 128 FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                );
                assert_eq!(
                    rows,
                    vec![vec![
                        Some("t".into()),
                        Some("TLSv1.2".into()),
                        Some("t".into())
                    ]]
                );
            }
        }

        // TLSv1.3 client check over both SSLRequest upgrade and direct ALPN `postgresql`.
        for direct in [false, true] {
            let mut stream = if direct {
                connect_tls_direct(
                    addr,
                    "localhost",
                    &ca.pem,
                    None,
                    &[&TLS13],
                    Some(ALPN_POSTGRESQL),
                )
            } else {
                connect_tls_upgrade(addr, "127.0.0.1", &ca.pem, None, &[&TLS13])
            };
            stream
                .write_all(&startup_packet("postgres", "postgres"))
                .expect("startup");
            stream.flush().expect("flush");
            read_until_ready_or_error(&mut stream).expect("ready");
            let show = query_rows(
                &mut stream,
                "SELECT current_setting('ssl'), current_setting('ssl_library'), current_setting('ssl_min_protocol_version')",
            );
            assert_eq!(
                show,
                vec![vec![
                    Some("on".into()),
                    Some("rustls".into()),
                    Some(minimum.into())
                ]]
            );
            let stat = query_rows(
                &mut stream,
                "SELECT ssl, version, cipher, bits FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            );
            let act = query_rows(
                &mut stream,
                "SELECT ssl, sslversion, sslcipher, sslbits FROM pg_stat_get_activity(pg_backend_pid())",
            );
            assert_eq!(stat.len(), 1);
            assert_eq!(stat[0][1].as_deref(), Some("TLSv1.3"));
            assert_eq!(stat, act);

            // Role visibility: unprivileged role sees nothing; pg_read_all_stats sees the row.
            send_query(&mut stream, "SET ROLE disabled");
            read_until_ready_or_error(&mut stream).expect("set role disabled");
            assert!(query_rows(
                &mut stream,
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
            )
            .is_empty());
            send_query(&mut stream, "RESET ROLE");
            read_until_ready_or_error(&mut stream).expect("reset role");
            send_query(&mut stream, "SET ROLE observer");
            read_until_ready_or_error(&mut stream).expect("set role observer");
            assert_eq!(
                query_rows(
                    &mut stream,
                    "SELECT ssl, version, cipher, bits FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
                ),
                stat
            );
        }

        // GSSENCRequest ('N') followed by SSLRequest ('S') upgrade.
        let mut gss = open_tcp(addr);
        assert_eq!(send_gssenc_request(&mut gss), b'N');
        assert_eq!(send_ssl_request(&mut gss), b'S');
        let mut gss_tls = complete_tls_client(
            gss,
            "localhost",
            make_client_config(&ca.pem, None, &[&TLS13], None),
        )
        .expect("gss then tls");
        gss_tls
            .write_all(&startup_packet("postgres", "postgres"))
            .expect("gss startup");
        gss_tls.flush().expect("flush");
        read_until_ready_or_error(&mut gss_tls).expect("gss ready");
        assert_eq!(
            query_rows(
                &mut gss_tls,
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
            ),
            vec![vec![Some("t".into())]]
        );

        server.shutdown().expect("shutdown");
    }

    // 2. Optional TLS: plaintext, SSLRequest upgrade, direct ALPN, and GSSENC + direct ALPN.
    let db = setup_db(&[], false);
    let mut opt_cfg = ServerConfig::loopback("main");
    opt_cfg.auth = AuthPolicy::Trust;
    opt_cfg
        .enable_optional_tls(&cert_path, &key_path, "TLSv1.2", None)
        .expect("opt tls");
    let opt_server = Server::start(db, opt_cfg).expect("opt server");
    let opt_addr = opt_server.tcp_addr().expect("opt addr");

    let mut plain = open_tcp(opt_addr);
    plain
        .write_all(&startup_packet("postgres", "postgres"))
        .expect("plain startup");
    read_until_ready_or_error(&mut plain).expect("plain ready");
    assert_eq!(
        query_rows(
            &mut plain,
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
        ),
        vec![vec![Some("f".into())]]
    );

    let mut direct_opt = connect_tls_direct(
        opt_addr,
        "localhost",
        &ca.pem,
        None,
        &[&TLS13],
        Some(ALPN_POSTGRESQL),
    );
    direct_opt
        .write_all(&startup_packet("postgres", "postgres"))
        .expect("direct startup");
    direct_opt.flush().expect("flush");
    read_until_ready_or_error(&mut direct_opt).expect("direct ready");
    assert_eq!(
        query_rows(
            &mut direct_opt,
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
        ),
        vec![vec![Some("t".into())]]
    );

    // After GSSENCRequest ('N'), PostgreSQL expects SSLRequest ('S') or a StartupMessage (direct TLS
    // is only valid as the very first byte of the connection).
    let mut gss_direct = open_tcp(opt_addr);
    assert_eq!(send_gssenc_request(&mut gss_direct), b'N');
    assert_eq!(send_ssl_request(&mut gss_direct), b'S');
    let mut gss_upgrade_tls = complete_tls_client(
        gss_direct,
        "localhost",
        make_client_config(&ca.pem, None, &[&TLS13], None),
    )
    .expect("gss then sslrequest upgrade tls");
    gss_upgrade_tls
        .write_all(&startup_packet("postgres", "postgres"))
        .expect("startup");
    gss_upgrade_tls.flush().expect("flush");
    read_until_ready_or_error(&mut gss_upgrade_tls).expect("ready");
    assert_eq!(
        query_rows(
            &mut gss_upgrade_tls,
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
        ),
        vec![vec![Some("t".into())]]
    );

    opt_server.shutdown().expect("opt shutdown");
}

#[test]
fn scram_sha256_plus_channel_binding_algorithms_and_mismatch_rejection() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Pure-Rust rcgen ECDSA certificates: SHA-256 (32B) and SHA-384 (48B).
    let ecdsa256 = generate_self_signed_server_cert(&PKCS_ECDSA_P256_SHA256);
    let ecdsa384 = generate_self_signed_server_cert(&PKCS_ECDSA_P384_SHA384);
    let ed25519 = generate_self_signed_server_cert(&PKCS_ED25519);

    // Ephemeral OpenSSL RSA certificates covering SHA-256 (32B), SHA-384 (48B), and SHA-512 (64B).
    let (rsa256_cert, rsa256_key, rsa256_pem, rsa256_der) =
        generate_openssl_rsa_cert(dir.path(), "rsa256", "-sha256");
    let (rsa384_cert, rsa384_key, rsa384_pem, rsa384_der) =
        generate_openssl_rsa_cert(dir.path(), "rsa384", "-sha384");
    let (rsa512_cert, rsa512_key, rsa512_pem, rsa512_der) =
        generate_openssl_rsa_cert(dir.path(), "rsa512", "-sha512");

    let ecdsa256_cert = write_pem(dir.path(), "ecdsa256.crt", &ecdsa256.pem, false);
    let ecdsa256_key = write_pem(dir.path(), "ecdsa256.key", &ecdsa256.key_pem, true);
    let ecdsa384_cert = write_pem(dir.path(), "ecdsa384.crt", &ecdsa384.pem, false);
    let ecdsa384_key = write_pem(dir.path(), "ecdsa384.key", &ecdsa384.key_pem, true);
    let ed25519_cert = write_pem(dir.path(), "ed25519.crt", &ed25519.pem, false);
    let ed25519_key = write_pem(dir.path(), "ed25519.key", &ed25519.key_pem, true);

    type CertCase<'a> = (&'a str, &'a Path, &'a Path, &'a str, &'a [u8], usize);
    let cases: [CertCase<'_>; 5] = [
        ("ecdsa-sha256", &ecdsa256_cert, &ecdsa256_key, &ecdsa256.pem, &ecdsa256.der, 32),
        ("ecdsa-sha384", &ecdsa384_cert, &ecdsa384_key, &ecdsa384.pem, &ecdsa384.der, 48),
        ("rsa-sha256", &rsa256_cert, &rsa256_key, &rsa256_pem, &rsa256_der, 32),
        ("rsa-sha384", &rsa384_cert, &rsa384_key, &rsa384_pem, &rsa384_der, 48),
        ("rsa-sha512", &rsa512_cert, &rsa512_key, &rsa512_pem, &rsa512_der, 64),
    ];

    for (label, cert_path, key_path, ca_pem, leaf_der, expected_len) in cases {
        let digest = expected_endpoint_digest(leaf_der)
            .unwrap_or_else(|| panic!("{label}: expected RFC 5929 digest"));
        assert_eq!(digest.len(), expected_len, "{label}: digest length mismatch");

        let db = setup_db(&[], false);
        let mut cfg = ServerConfig::loopback("main");
        cfg.auth = AuthPolicy::ScramSha256;
        cfg.require_tls(cert_path, key_path, "TLSv1.2")
            .unwrap_or_else(|e| panic!("{label}: require tls failed: {e:?}"));
        let server = Server::start(db, cfg).expect("server start");
        let addr = server.tcp_addr().expect("addr");

        // 1. Exact SCRAM-SHA-256-PLUS succeeds over TLSv1.2 and TLSv1.3 (direct ALPN).
        for (versions, direct) in [(&[&TLS12][..], false), (&[&TLS13][..], true)] {
            let mut s = if direct {
                connect_tls_direct(addr, "localhost", ca_pem, None, versions, Some(ALPN_POSTGRESQL))
            } else {
                connect_tls_upgrade(addr, "localhost", ca_pem, None, versions)
            };
            let offered = scram_authenticate(
                &mut s,
                "postgres",
                "postgres",
                TEST_PASSWORD,
                SASL_SCRAM_SHA_256_PLUS,
                "p=tls-server-end-point,,",
                &digest,
            )
            .unwrap_or_else(|e| panic!("{label}: SCRAM-PLUS failed: {e:?}"));
            assert_eq!(
                offered,
                vec![SASL_SCRAM_SHA_256_PLUS, SASL_SCRAM_SHA_256],
                "{label}: unexpected SASL mechanisms"
            );
            assert_eq!(query_rows(&mut s, "SELECT 42"), vec![vec![Some("42".into())]]);
        }

        // 2. Wrong channel binding digest (single flipped byte) is rejected with 08P01.
        let mut bad_digest = digest.clone();
        bad_digest[0] ^= 0x01;
        let mut s = connect_tls_upgrade(addr, "localhost", ca_pem, None, &[&TLS13]);
        let (code, msg) = scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            TEST_PASSWORD,
            SASL_SCRAM_SHA_256_PLUS,
            "p=tls-server-end-point,,",
            &bad_digest,
        )
        .expect_err("flipped channel binding digest must be rejected");
        assert_eq!(code.as_deref(), Some("08P01"), "{label}: {msg:?}");

        // 3. Empty channel binding digest under PLUS is rejected with 08P01.
        let mut s = connect_tls_upgrade(addr, "localhost", ca_pem, None, &[&TLS13]);
        let (code, _) = scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            TEST_PASSWORD,
            SASL_SCRAM_SHA_256_PLUS,
            "p=tls-server-end-point,,",
            &[],
        )
        .expect_err("empty channel binding must be rejected");
        assert_eq!(code.as_deref(), Some("08P01"), "{label}");

        // 4. Plain SCRAM-SHA-256 with `n,,` succeeds (client disabled channel binding).
        let mut s = connect_tls_upgrade(addr, "localhost", ca_pem, None, &[&TLS13]);
        scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            TEST_PASSWORD,
            SASL_SCRAM_SHA_256,
            "n,,",
            &[],
        )
        .unwrap_or_else(|e| panic!("{label}: n,, SCRAM failed: {e:?}"));

        // 5. Downgrade claim (`y,,` when server offered PLUS) is rejected with 08P01.
        let mut s = connect_tls_upgrade(addr, "localhost", ca_pem, None, &[&TLS13]);
        let (code, _) = scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            TEST_PASSWORD,
            SASL_SCRAM_SHA_256,
            "y,,",
            &[],
        )
        .expect_err("y,, downgrade must be rejected when PLUS is offered");
        assert_eq!(code.as_deref(), Some("08P01"), "{label}");

        // 6. Wrong password with valid channel binding returns 28P01.
        let mut s = connect_tls_upgrade(addr, "localhost", ca_pem, None, &[&TLS13]);
        let (code, _) = scram_authenticate(
            &mut s,
            "postgres",
            "postgres",
            "wrong-password",
            SASL_SCRAM_SHA_256_PLUS,
            "p=tls-server-end-point,,",
            &digest,
        )
        .expect_err("wrong password must fail");
        assert_eq!(code.as_deref(), Some("28P01"), "{label}");

        server.shutdown().expect("shutdown");
    }

    // Ed25519 certificate has no RFC 5929 hash digest: server omits SCRAM-SHA-256-PLUS.
    assert!(expected_endpoint_digest(&ed25519.der).is_none());
    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::ScramSha256;
    cfg.require_tls(&ed25519_cert, &ed25519_key, "TLSv1.3")
        .expect("ed25519 tls");
    let server = Server::start(db, cfg).expect("ed25519 server");
    let addr = server.tcp_addr().expect("addr");

    let mut s = connect_tls_upgrade(addr, "localhost", &ed25519.pem, None, &[&TLS13]);
    let offered = scram_authenticate(
        &mut s,
        "postgres",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256,
        "y,,",
        &[],
    )
    .expect("ed25519 y,, SCRAM should succeed when PLUS is unavailable");
    assert_eq!(offered, vec![SASL_SCRAM_SHA_256]);

    let mut s = connect_tls_upgrade(addr, "localhost", &ed25519.pem, None, &[&TLS13]);
    let (code, _) = scram_authenticate(
        &mut s,
        "postgres",
        "postgres",
        TEST_PASSWORD,
        SASL_SCRAM_SHA_256_PLUS,
        "p=tls-server-end-point,,",
        &[0u8; 32],
    )
    .expect_err("ed25519 must reject SCRAM-PLUS");
    assert_eq!(code.as_deref(), Some("28000"));
    server.shutdown().expect("ed25519 shutdown");
}

#[test]
fn optional_tls_handles_split_tcp_ssl_and_gssenc_requests() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = generate_ca("split-ca", &PKCS_ECDSA_P256_SHA256, 1);
    let srv = issue_server_cert(&ca, "localhost", &PKCS_ECDSA_P256_SHA256, 2);
    let cert_path = write_pem(dir.path(), "server.crt", &srv.pem, false);
    let key_path = write_pem(dir.path(), "server.key", &srv.key_pem, true);

    let db = setup_db(&[], false);
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Trust;
    cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", None)
        .expect("optional tls");
    let server = Server::start(db, cfg).expect("server");
    let addr = server.tcp_addr().expect("addr");

    let send_split = |tcp: &mut TcpStream, code: u32| -> u8 {
        let mut packet = [0u8; 8];
        packet[..4].copy_from_slice(&8u32.to_be_bytes());
        packet[4..].copy_from_slice(&code.to_be_bytes());
        tcp.set_nodelay(true).expect("nodelay");
        tcp.write_all(&packet[..4]).expect("first half");
        std::thread::sleep(Duration::from_millis(10));
        tcp.write_all(&packet[4..]).expect("second half");
        let mut ans = [0u8; 1];
        tcp.read_exact(&mut ans).expect("answer");
        ans[0]
    };

    // Split SSLRequest.
    let mut tcp = open_tcp(addr);
    assert_eq!(send_split(&mut tcp, SSL_REQUEST_CODE), b'S');
    let mut s = complete_tls_client(
        tcp,
        "localhost",
        make_client_config(&ca.pem, None, &[&TLS13], None),
    )
    .expect("split sslrequest tls");
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("startup");
    s.flush().expect("flush");
    read_until_ready_or_error(&mut s).expect("ready");
    assert_eq!(
        query_rows(&mut s, "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"),
        vec![vec![Some("t".into())]]
    );

    // Split GSSENCRequest followed by split SSLRequest.
    let mut tcp = open_tcp(addr);
    assert_eq!(send_split(&mut tcp, GSSENC_REQUEST_CODE), b'N');
    assert_eq!(send_split(&mut tcp, SSL_REQUEST_CODE), b'S');
    let mut s = complete_tls_client(
        tcp,
        "localhost",
        make_client_config(&ca.pem, None, &[&TLS13], None),
    )
    .expect("split gssenc+sslrequest tls");
    s.write_all(&startup_packet("postgres", "postgres"))
        .expect("startup");
    s.flush().expect("flush");
    read_until_ready_or_error(&mut s).expect("ready");
    assert_eq!(
        query_rows(&mut s, "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"),
        vec![vec![Some("t".into())]]
    );

    server.shutdown().expect("shutdown");
}
