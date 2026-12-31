// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;
use std::net::TcpListener;
use std::time::Duration;

fn make_optional_tls_config() -> (tempfile::TempDir, ServerConfig) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("self-signed");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    std::fs::write(&cert_path, cert.cert.pem()).expect("write cert");
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
    let mut cfg = ServerConfig::loopback("main");
    cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", None).expect("optional tls");
    (dir, cfg)
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let client = TcpStream::connect(addr).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    (server, client)
}

#[test]
fn enable_optional_tls_with_crl_requires_ca() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("self-signed");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    let crl_path = dir.path().join("crl.pem");
    std::fs::write(&cert_path, cert.cert.pem()).expect("write cert");
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).expect("write key");
    std::fs::write(&crl_path, "").expect("write crl");
    let mut cfg = ServerConfig::loopback("main");
    let err = cfg
        .enable_optional_tls_with_crl(&cert_path, &key_path, "TLSv1.2", None, Some(&crl_path))
        .expect_err("crl without ca must fail");
    assert_eq!(err.sqlstate.code(), "22023");
}

#[test]
fn optional_tls_split_gss_clears_timeouts_and_rejects_duplicate_gss() {
    let (_dir, cfg) = make_optional_tls_config();
    let (server, mut client) = tcp_pair();
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("client timeout");
    let writer = std::thread::spawn(move || {
        let mut gss = [0u8; 8];
        gss[..4].copy_from_slice(&8u32.to_be_bytes());
        gss[4..8].copy_from_slice(&GSSENC_REQUEST_CODE.to_be_bytes());
        // Split the first GSSENCRequest across two segments to exercise partial-header handling.
        client.write_all(&gss[..4]).expect("gss part 1");
        std::thread::sleep(Duration::from_millis(20));
        client.write_all(&gss[4..]).expect("gss part 2");
        let mut answer = [0u8; 1];
        client.read_exact(&mut answer).expect("read gss answer");
        assert_eq!(answer, [b'N']);
        // Send a duplicate GSSENCRequest.
        client.write_all(&gss).expect("dup gss");
        client
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    let accepted = accept(Stream::Tcp(server), &cfg, deadline).expect("tls accept");
    assert!(accepted.saw_gss, "accepted must report saw_gss=true");
    let Stream::Tcp(ref sock) = accepted.stream else {
        panic!("expected plaintext TCP fallback");
    };
    assert_eq!(sock.read_timeout().expect("read_timeout"), None);
    assert_eq!(sock.write_timeout().expect("write_timeout"), None);

    let db = pgarbor::Database::in_memory().expect("db");
    let shared = crate::shared::Shared::new(db, cfg.clone());
    let mut io = crate::conn_io::ConnIo::new(accepted.stream, 1, &cfg).expect("conn_io");
    io.reader.prepend(&accepted.prefetched);
    let err = crate::startup_flow::negotiate_with_gss(&mut io, &shared, deadline, accepted.saw_gss)
        .expect_err("duplicate GSSENCRequest must be rejected");
    match err {
        crate::error::WireError::Pg(pg) => assert_eq!(pg.sqlstate.code(), "08P01"),
        other => panic!("expected 08P01, got {other:?}"),
    }
    let _ = writer.join().expect("join writer");
}

fn write_self_signed(cert_path: &Path, key_path: &Path, san: &str) {
    let cert = rcgen::generate_simple_self_signed(vec![san.into()]).expect("self-signed");
    std::fs::write(cert_path, cert.cert.pem()).expect("write cert");
    std::fs::write(key_path, cert.key_pair.serialize_pem()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
}

#[test]
fn reloadable_tls_config_reloads_and_preserves_previous_on_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    write_self_signed(&cert_path, &key_path, "first.local");

    let mut cfg = ServerConfig::loopback("main");
    cfg.require_tls(&cert_path, &key_path, "TLSv1.2").expect("require tls");
    // Failed configure must not clear the active policy or identity.
    assert!(cfg.require_tls(&dir.path().join("missing.crt"), &key_path, "TLSv1.2").is_err());
    assert_eq!(cfg.tls, TlsPolicy::Required);
    let identity = cfg.tls_identity.as_ref().expect("identity preserved");
    let reloadable = identity.reloadable();
    let (initial_cfg, initial_ep) = reloadable.current_snapshot();
    let initial_ptr = Arc::as_ptr(&initial_cfg);
    assert!(initial_ep.is_some());
    let (s1, _c1) = tcp_pair();
    let st1 = Arc::new(Mutex::new(rustls::ServerConnection::new(initial_cfg).expect("conn1")));
    identity.record_endpoint(&st1, initial_ep.clone());
    let tls1 = Stream::Tls { socket: s1, state: st1 };
    assert_eq!(identity.channel_binding(&tls1), initial_ep);
    assert_eq!(identity.channel_binding(&Stream::Tcp(tcp_pair().0)), None);
    // Reload swaps snapshot, while pre-reload connection keeps its handshake-time digest.
    write_self_signed(&cert_path, &key_path, "second.local");
    reloadable.reload().expect("reload succeeds");
    let (reloaded_cfg, reloaded_ep) = reloadable.current_snapshot();
    assert_ne!(Arc::as_ptr(&reloaded_cfg), initial_ptr);
    assert_ne!(reloaded_ep, initial_ep);
    assert_eq!(identity.channel_binding(&tls1), initial_ep);
    let (s2, _c2) = tcp_pair();
    let st2 = Arc::new(Mutex::new(rustls::ServerConnection::new(reloaded_cfg.clone()).expect("conn2")));
    identity.record_endpoint(&st2, reloaded_ep.clone());
    assert_eq!(identity.channel_binding(&Stream::Tls { socket: s2, state: st2 }), reloaded_ep);
    // Failed reloads preserve the previous valid config and digest.
    let before_err_ptr = Arc::as_ptr(&reloaded_cfg);
    std::fs::write(&key_path, "not a valid pem").expect("corrupt key");
    assert!(reloadable.reload().is_err());
    assert_eq!(Arc::as_ptr(&reloadable.current_config()), before_err_ptr);
    assert_eq!(reloadable.current_endpoint(), reloaded_ep);
    std::fs::remove_file(&cert_path).expect("remove cert");
    assert!(reloadable.reload().is_err());
    assert_eq!(Arc::as_ptr(&reloadable.current_config()), before_err_ptr);
}

fn generate_ca_and_crl(cn: &str, serial: u64) -> (String, String) {
    use rcgen::{
        BasicConstraints, CertificateParams, CertificateRevocationListParams, DistinguishedName,
        DnType, IsCa, KeyPair, KeyUsagePurpose, RevocationReason, RevokedCertParams,
        SerialNumber,
    };
    use std::time::{Duration, SystemTime};
    let key = KeyPair::generate().expect("ca key");
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let cert = params.self_signed(&key).expect("ca cert");
    let now = SystemTime::now();
    let crl_params = CertificateRevocationListParams {
        this_update: (now - Duration::from_secs(60)).into(),
        next_update: (now + Duration::from_secs(3600)).into(),
        crl_number: SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs: vec![RevokedCertParams {
            serial_number: SerialNumber::from(serial),
            revocation_time: (now - Duration::from_secs(30)).into(),
            reason_code: Some(RevocationReason::KeyCompromise),
            invalidity_date: None,
        }],
        key_identifier_method: rcgen::KeyIdMethod::Sha256,
    };
    let crl = crl_params.signed_by(&cert, &key).expect("sign crl");
    (cert.pem(), crl.pem().expect("crl pem"))
}

#[test]
fn ssl_crl_dir_validates_loads_multiple_files_and_reloads_atomically() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    write_self_signed(&cert_path, &key_path, "localhost");

    let (ca1, crl1) = generate_ca_and_crl("ca-one", 10);
    let (ca2, crl2) = generate_ca_and_crl("ca-two", 20);
    let ca_path = dir.path().join("ca.pem");
    std::fs::write(&ca_path, format!("{ca1}{ca2}")).expect("write ca");

    // 1. Optional TLS rejects ssl_crl_dir without ssl_ca_file.
    let crl_dir = dir.path().join("crls");
    std::fs::create_dir(&crl_dir).expect("mkdir crls");
    let mut cfg = ServerConfig::loopback("main");
    let crl_sources = CrlSources { file: None, dir: Some(&crl_dir) };
    let err = cfg
        .enable_optional_tls_with_crls(&cert_path, &key_path, "TLSv1.2", None, crl_sources)
        .expect_err("crl_dir requires ca");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("ssl_crl_dir requires ssl_ca_file"));

    // 2. Empty directory, missing directory, and non-directory path fail loudly.
    assert!(
        cfg.require_mutual_tls_with_crls(
            &cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa, crl_sources
        )
        .is_err()
    );
    let missing_dir = dir.path().join("missing");
    assert!(
        cfg.require_mutual_tls_with_crls(
            &cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa,
            CrlSources { file: None, dir: Some(&missing_dir) }
        )
        .is_err()
    );
    assert!(
        cfg.require_mutual_tls_with_crls(
            &cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa,
            CrlSources { file: None, dir: Some(&ca_path) }
        )
        .is_err()
    );

    // 3. Valid directory with two CRL files succeeds and reports ssl_crl_dir in settings().
    std::fs::write(crl_dir.join("01-ca1.crl"), &crl1).expect("write crl1");
    std::fs::write(crl_dir.join("02-ca2.pem"), &crl2).expect("write crl2");
    cfg.require_mutual_tls_with_crls(
        &cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyCa, crl_sources,
    )
    .expect("valid crl_dir");
    let id = cfg.tls_identity.as_ref().expect("identity");
    assert!(
        id.settings().iter().any(|(k, v)| k == "ssl_crl_dir" && v == crl_dir.to_string_lossy().as_ref())
    );
    let before = id.reloadable().current_config();

    // 4. Duplicate issuer or corrupt file fails reload and preserves active config.
    std::fs::write(crl_dir.join("03-dup.crl"), &crl1).expect("write dup");
    assert!(id.reload().is_err());
    assert_eq!(Arc::as_ptr(&id.reloadable().current_config()), Arc::as_ptr(&before));
    std::fs::write(crl_dir.join("03-dup.crl"), "not pem").expect("write bad");
    assert!(id.reload().is_err());
    assert_eq!(Arc::as_ptr(&id.reloadable().current_config()), Arc::as_ptr(&before));
    std::fs::remove_file(crl_dir.join("03-dup.crl")).expect("rm bad");
    id.reload().expect("reload recovers");
}
