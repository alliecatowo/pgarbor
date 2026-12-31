// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;
use std::net::TcpListener;
use std::sync::Arc;

use pgarbor::Database;
use rustls::pki_types::PrivateKeyDer;

use crate::client::WireClient;
use crate::config::ServerConfig;
use crate::server::Server;

struct TestPki {
    _dir: tempfile::TempDir,
    ca_path: PathBuf,
    wrong_ca_path: PathBuf,
    leaf_cert_path: PathBuf,
    leaf_key_path: PathBuf,
    expired_cert_path: PathBuf,
    expired_key_path: PathBuf,
}

fn write_key(path: &Path, pem: &str) {
    std::fs::write(path, pem).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
}

fn make_ca(cn: &str) -> (rcgen::Certificate, rcgen::KeyPair) {
    use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose};
    let key = KeyPair::generate().expect("ca key");
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let cert = params.self_signed(&key).expect("ca cert");
    (cert, key)
}

fn make_leaf(
    ca_cert: &rcgen::Certificate,
    ca_key: &rcgen::KeyPair,
    sans: Vec<String>,
    expired: bool,
) -> (String, String) {
    use rcgen::{CertificateParams, KeyPair, KeyUsagePurpose, ExtendedKeyUsagePurpose};
    let key = KeyPair::generate().expect("leaf key");
    let mut params = CertificateParams::new(sans).expect("leaf params");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    if expired {
        let now = std::time::SystemTime::now();
        params.not_before = (now - Duration::from_secs(7200)).into();
        params.not_after = (now - Duration::from_secs(3600)).into();
    }
    let cert = params.signed_by(&key, ca_cert, ca_key).expect("sign leaf");
    (cert.pem(), key.serialize_pem())
}

fn build_test_pki(sans: Vec<String>) -> TestPki {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ca, ca_key) = make_ca("pgarbor-test-ca");
    let (wrong_ca, _) = make_ca("pgarbor-wrong-ca");
    let (leaf_pem, leaf_key_pem) = make_leaf(&ca, &ca_key, sans.clone(), false);
    let (expired_pem, expired_key_pem) = make_leaf(&ca, &ca_key, sans, true);

    let ca_path = dir.path().join("ca.pem");
    let wrong_ca_path = dir.path().join("wrong-ca.pem");
    let leaf_cert_path = dir.path().join("server.crt");
    let leaf_key_path = dir.path().join("server.key");
    let expired_cert_path = dir.path().join("expired.crt");
    let expired_key_path = dir.path().join("expired.key");

    std::fs::write(&ca_path, ca.pem()).expect("write ca");
    std::fs::write(&wrong_ca_path, wrong_ca.pem()).expect("write wrong ca");
    std::fs::write(&leaf_cert_path, leaf_pem).expect("write leaf");
    write_key(&leaf_key_path, &leaf_key_pem);
    std::fs::write(&expired_cert_path, expired_pem).expect("write expired");
    write_key(&expired_key_path, &expired_key_pem);

    TestPki {
        _dir: dir,
        ca_path,
        wrong_ca_path,
        leaf_cert_path,
        leaf_key_path,
        expired_cert_path,
        expired_key_path,
    }
}

fn start_tls_pg_server(cert: &Path, key: &Path) -> Server {
    let db = Database::in_memory().expect("db");
    let mut cfg = ServerConfig::loopback("main");
    cfg.require_tls(cert, key, "TLSv1.2").expect("require_tls");
    Server::start(db, cfg).expect("start tls server")
}

fn start_plain_pg_server() -> Server {
    let db = Database::in_memory().expect("db");
    let cfg = ServerConfig::loopback("main");
    Server::start(db, cfg).expect("start plain server")
}

#[test]
fn sslmode_parse_and_validation() {
    assert_eq!(SslMode::parse("disable").unwrap(), SslMode::Disable);
    assert_eq!(SslMode::parse("PREFER").unwrap(), SslMode::Prefer);
    assert_eq!(SslMode::parse("Require").unwrap(), SslMode::Require);
    assert_eq!(SslMode::parse("verify-ca").unwrap(), SslMode::VerifyCa);
    assert_eq!(SslMode::parse("VERIFY-FULL").unwrap(), SslMode::VerifyFull);
    for bad in ["", "allow", "verify", "on", "off", "true"] {
        let err = SslMode::parse(bad).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad={bad}");
    }
    let err = connect_tls_tcp("127.0.0.1", 443, Duration::from_secs(1), None, true, false).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn pg_sslmode_matrix_over_loopback() {
    let pki = build_test_pki(vec!["localhost".into(), "127.0.0.1".into()]);
    let tls_srv = start_tls_pg_server(&pki.leaf_cert_path, &pki.leaf_key_path);
    let port = tls_srv.tcp_addr().expect("tcp_addr").port();

    // require without root_cert -> succeeds over TLS
    let mut c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Require, ..Default::default() },
    ).expect("require no ca");
    assert!(c.is_tls());
    assert_eq!(c.simple_query("SELECT 1").expect("q").results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    let _ = c.terminate();

    // require with matching root_cert -> succeeds
    let c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Require, root_cert: Some(pki.ca_path.clone()), ..Default::default() },
    ).expect("require with matching ca");
    assert!(c.is_tls());
    let _ = c.terminate();

    // require with wrong root_cert -> fails (matching libpq)
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Require, root_cert: Some(pki.wrong_ca_path.clone()), ..Default::default() },
    ).is_err());

    // verify-ca with matching CA and mismatched hostname -> succeeds
    let c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions {
            sslmode: SslMode::VerifyCa,
            root_cert: Some(pki.ca_path.clone()),
            server_name: Some("wrong.host.invalid".into()),
            ..Default::default()
        },
    ).expect("verify-ca ignores hostname mismatch");
    assert!(c.is_tls());
    let _ = c.terminate();

    // verify-ca with wrong CA -> fails
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::VerifyCa, root_cert: Some(pki.wrong_ca_path.clone()), ..Default::default() },
    ).is_err());

    // verify-full with matching CA + matching IP SAN -> succeeds
    let c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::VerifyFull, root_cert: Some(pki.ca_path.clone()), ..Default::default() },
    ).expect("verify-full ip san");
    assert!(c.is_tls());
    let _ = c.terminate();

    // verify-full with matching CA + matching DNS SAN via server_name -> succeeds
    let c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions {
            sslmode: SslMode::VerifyFull,
            root_cert: Some(pki.ca_path.clone()),
            server_name: Some("localhost".into()),
            ..Default::default()
        },
    ).expect("verify-full dns san");
    assert!(c.is_tls());
    let _ = c.terminate();

    // verify-full with matching CA + wrong hostname -> fails
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions {
            sslmode: SslMode::VerifyFull,
            root_cert: Some(pki.ca_path.clone()),
            server_name: Some("wrong.host.invalid".into()),
            ..Default::default()
        },
    ).is_err());

    // verify-full with wrong CA + matching hostname -> fails
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::VerifyFull, root_cert: Some(pki.wrong_ca_path.clone()), ..Default::default() },
    ).is_err());

    // prefer against TLS server -> negotiates TLS
    let c = WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Prefer, ..Default::default() },
    ).expect("prefer against tls");
    assert!(c.is_tls());
    let _ = c.terminate();

    // disable against require_tls server -> fails
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Disable, ..Default::default() },
    ).is_err());

    tls_srv.shutdown().expect("shutdown tls_srv");

    // verify-ca with expired leaf signed by trusted CA -> fails
    let exp_srv = start_tls_pg_server(&pki.expired_cert_path, &pki.expired_key_path);
    let exp_port = exp_srv.tcp_addr().expect("exp addr").port();
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", exp_port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::VerifyCa, root_cert: Some(pki.ca_path.clone()), ..Default::default() },
    ).is_err());
    exp_srv.shutdown().expect("shutdown exp_srv");

    // prefer against plaintext server -> falls back to plaintext
    let plain_srv = start_plain_pg_server();
    let plain_port = plain_srv.tcp_addr().expect("plain addr").port();
    let c = WireClient::connect_host_tls(
        "127.0.0.1", plain_port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Prefer, ..Default::default() },
    ).expect("prefer against plain");
    assert!(!c.is_tls());
    let _ = c.terminate();

    // require against plaintext server -> fails
    assert!(WireClient::connect_host_tls(
        "127.0.0.1", plain_port, "postgres", "postgres", None,
        &TlsClientOptions { sslmode: SslMode::Require, ..Default::default() },
    ).is_err());
    plain_srv.shutdown().expect("shutdown plain_srv");
}

#[test]
fn connect_tls_tcp_verifies_ca_and_hostname_for_https() {
    let pki = build_test_pki(vec!["127.0.0.1".into()]);
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&pki.leaf_cert_path)
        .expect("open cert")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("parse cert");
    let key = PrivateKeyDer::from_pem_file(&pki.leaf_key_path).expect("parse key");
    let provider = Arc::new(aws_lc_rs::default_provider());
    let srv_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("srv_cfg"),
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let bg = std::thread::spawn(move || {
        for _ in 0..2 {
            let (sock, _) = listener.accept().expect("accept");
            let conn = rustls::ServerConnection::new(srv_cfg.clone()).expect("conn");
            let mut tls = rustls::StreamOwned::new(conn, sock);
            let mut buf = [0u8; 4];
            if tls.read_exact(&mut buf).is_ok() {
                let _ = tls.write_all(b"pong");
                let _ = tls.flush();
            }
        }
    });

    let mut s = connect_tls_tcp("127.0.0.1", addr.port(), Duration::from_secs(5), Some(&pki.ca_path), true, true)
        .expect("connect_tls_tcp valid");
    assert!(s.peer_certs_present());
    assert!(s.protocol_version().is_some());
    s.write_all(b"ping").expect("write");
    s.flush().expect("flush");
    let mut reply = [0u8; 4];
    s.read_exact(&mut reply).expect("read");
    assert_eq!(&reply, b"pong");
    drop(s);

    assert!(connect_tls_tcp("127.0.0.1", addr.port(), Duration::from_secs(5), Some(&pki.wrong_ca_path), true, true).is_err());
    bg.join().expect("join");
}
