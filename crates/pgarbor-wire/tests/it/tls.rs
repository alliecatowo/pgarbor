use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use pgarbor::Database;
use pgarbor_wire::hba::Rules;
use pgarbor_wire::tls::ClientCert;
use pgarbor_wire::{Server, ServerConfig, TlsPolicy};
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, SanType};
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

fn write_pem_files(certs: &TestCerts) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    let ca_path = dir.path().join("ca.crt");
    std::fs::write(&cert_path, &certs.server_cert_pem).expect("write cert");
    std::fs::write(&key_path, &certs.server_key_pem).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
    std::fs::write(&ca_path, &certs.ca_pem).expect("write ca");
    (dir, cert_path, key_path, ca_path)
}

struct TestCerts {
    ca_pem: String,
    server_cert_pem: String,
    server_key_pem: String,
    client_cert_pem: String,
    client_key_pem: String,
    other_client_cert_pem: String,
    other_client_key_pem: String,
}

fn generate_certs() -> TestCerts {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "pgarbor-test-ca");
    ca_params.distinguished_name = ca_dn;
    let ca_key = KeyPair::generate().expect("ca key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("ca cert");

    let mut srv_params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    srv_params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse().expect("ip")));
    let mut srv_dn = DistinguishedName::new();
    srv_dn.push(DnType::CommonName, "localhost");
    srv_params.distinguished_name = srv_dn;
    let srv_key = KeyPair::generate().expect("srv key");
    let srv_cert = srv_params.signed_by(&srv_key, &ca_cert, &ca_key).expect("srv cert");

    let mut cli_params = CertificateParams::new(Vec::<String>::new()).expect("cli params");
    let mut cli_dn = DistinguishedName::new();
    cli_dn.push(DnType::CommonName, "alice");
    cli_params.distinguished_name = cli_dn;
    let cli_key = KeyPair::generate().expect("cli key");
    let cli_cert = cli_params.signed_by(&cli_key, &ca_cert, &ca_key).expect("cli cert");

    let mut rogue_ca_params = CertificateParams::new(Vec::<String>::new()).expect("rogue ca params");
    rogue_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let rogue_ca_key = KeyPair::generate().expect("rogue ca key");
    let rogue_ca_cert = rogue_ca_params.self_signed(&rogue_ca_key).expect("rogue ca cert");

    let mut other_params = CertificateParams::new(Vec::<String>::new()).expect("other params");
    let mut other_dn = DistinguishedName::new();
    other_dn.push(DnType::CommonName, "mallory");
    other_params.distinguished_name = other_dn;
    let other_key = KeyPair::generate().expect("other key");
    let other_cert = other_params
        .signed_by(&other_key, &rogue_ca_cert, &rogue_ca_key)
        .expect("other cert");

    TestCerts {
        ca_pem: ca_cert.pem(),
        server_cert_pem: srv_cert.pem(),
        server_key_pem: srv_key.serialize_pem(),
        client_cert_pem: cli_cert.pem(),
        client_key_pem: cli_key.serialize_pem(),
        other_client_cert_pem: other_cert.pem(),
        other_client_key_pem: other_key.serialize_pem(),
    }
}

fn load_certs(pem: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse certs")
}

fn load_key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).expect("parse key")
}

fn client_config(ca_pem: &str, client_pair: Option<(&str, &str)>) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for cert in load_certs(ca_pem) {
        roots.add(cert).expect("add root");
    }
    let builder = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots);
    let cfg = match client_pair {
        Some((c, k)) => builder.with_client_auth_cert(load_certs(c), load_key(k)).expect("client cert"),
        None => builder.with_no_client_auth(),
    };
    Arc::new(cfg)
}

fn send_ssl_request(tcp: &mut TcpStream) -> u8 {
    tcp.write_all(&8u32.to_be_bytes()).expect("len");
    tcp.write_all(&80_877_103u32.to_be_bytes()).expect("SSLRequest");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("ssl answer");
    ans[0]
}

fn tls_connect(
    addr: SocketAddr,
    server_name: &str,
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
) -> StreamOwned<ClientConnection, TcpStream> {
    let mut tcp = TcpStream::connect(addr).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(5))).expect("write timeout");
    assert_eq!(send_ssl_request(&mut tcp), b'S');
    let name = ServerName::try_from(server_name.to_string()).expect("server name");
    let mut conn = ClientConnection::new(client_config(ca_pem, client_pair), name).expect("client conn");
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).expect("tls handshake");
    }
    StreamOwned::new(conn, tcp)
}

fn startup_packet(user: &str, db: &str) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(db.as_bytes());
    body.extend_from_slice(b"\0\0");
    let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    pkt.extend(body);
    pkt
}

fn read_frame(s: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    if let Err(e) = s.read_exact(&mut hdr) {
        panic!("frame header failed: {e:?}");
    }
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body).expect("frame body");
    (hdr[0], body)
}

type WireFrame = (u8, Vec<u8>);

fn read_until_ready_or_error(s: &mut impl Read) -> Result<Vec<WireFrame>, WireFrame> {
    let mut frames = Vec::new();
    loop {
        let (tag, body) = read_frame(s);
        if tag == b'E' {
            return Err((tag, body));
        }
        frames.push((tag, body));
        if tag == b'Z' {
            return Ok(frames);
        }
    }
}

fn send_query(s: &mut impl Write, sql: &str) {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    s.write_all(&[b'Q']).expect("tag");
    s.write_all(&((body.len() + 4) as u32).to_be_bytes()).expect("len");
    s.write_all(&body).expect("body");
    s.flush().expect("flush");
}

fn decode_rows(frames: &[(u8, Vec<u8>)]) -> Vec<Vec<Option<String>>> {
    frames
        .iter()
        .filter(|(tag, _)| *tag == b'D')
        .map(|(_, body)| {
            let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
            let mut pos = 2usize;
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
                pos += 4;
                if len < 0 {
                    row.push(None);
                } else {
                    let n = len as usize;
                    row.push(Some(String::from_utf8(body[pos..pos + n].to_vec()).expect("utf8")));
                    pos += n;
                }
            }
            row
        })
        .collect()
}

fn error_code(body: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos < body.len() && body[pos] != 0 {
        let field = body[pos];
        pos += 1;
        let end = body[pos..].iter().position(|&b| b == 0)?;
        let val = std::str::from_utf8(&body[pos..pos + end]).ok()?;
        pos += end + 1;
        if field == b'C' {
            return Some(val.to_string());
        }
    }
    None
}

#[test]
fn tls_handshake_query_and_pg_stat_ssl_with_and_without_client_cert() {
    let certs = generate_certs();
    let (_dir, cert_path, key_path, ca_path) = write_pem_files(&certs);

    let db = Database::in_memory().expect("db");
    let mut cfg = ServerConfig::loopback("main");
    cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", Some(&ca_path))
        .expect("tls cfg");
    let server = Server::start(db, cfg).expect("server");
    let addr = server.tcp_addr().expect("addr");

    // 1. Plaintext TCP (sslmode=disable / prefer fallback) works under TlsPolicy::Optional
    let mut plain = TcpStream::connect(addr).expect("plain connect");
    plain.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    plain.write_all(&startup_packet("postgres", "postgres")).expect("startup");
    read_until_ready_or_error(&mut plain).expect("plain ready");
    send_query(&mut plain, "SELECT ssl, version, cipher FROM pg_stat_ssl WHERE pid = pg_backend_pid()");
    let plain_rows = decode_rows(&read_until_ready_or_error(&mut plain).expect("plain query"));
    assert_eq!(plain_rows, vec![vec![Some("f".into()), None, None]]);

    // 2. TLS without client cert (verify-full against localhost SAN)
    let mut tls = tls_connect(addr, "localhost", &certs.ca_pem, None);
    tls.write_all(&startup_packet("postgres", "postgres")).expect("tls startup");
    tls.flush().expect("flush");
    read_until_ready_or_error(&mut tls).expect("tls ready");
    send_query(
        &mut tls,
        "SELECT ssl, version, cipher, bits, client_dn, client_serial, issuer_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
    );
    let rows = decode_rows(&read_until_ready_or_error(&mut tls).expect("tls query"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_deref(), Some("t"));
    assert!(matches!(rows[0][1].as_deref(), Some("TLSv1.2" | "TLSv1.3")));
    assert!(rows[0][2].as_deref().is_some_and(|c| !c.is_empty()));
    assert!(rows[0][3].as_deref().and_then(|b| b.parse::<i32>().ok()).is_some_and(|b| b >= 128));
    assert_eq!(rows[0][4], None);
    assert_eq!(rows[0][5], None);
    assert_eq!(rows[0][6], None);

    // 3. TLS with valid CA-signed client cert populates client_dn, client_serial, issuer_dn
    let mut mtls = tls_connect(
        addr,
        "127.0.0.1",
        &certs.ca_pem,
        Some((&certs.client_cert_pem, &certs.client_key_pem)),
    );
    mtls.write_all(&startup_packet("postgres", "postgres")).expect("mtls startup");
    mtls.flush().expect("flush");
    read_until_ready_or_error(&mut mtls).expect("mtls ready");
    send_query(
        &mut mtls,
        "SELECT ssl, client_dn, client_serial IS NOT NULL, issuer_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
    );
    let mtls_rows = decode_rows(&read_until_ready_or_error(&mut mtls).expect("mtls query"));
    assert_eq!(mtls_rows.len(), 1);
    assert_eq!(mtls_rows[0][0].as_deref(), Some("t"));
    assert_eq!(mtls_rows[0][1].as_deref(), Some("/CN=alice"));
    assert_eq!(mtls_rows[0][2].as_deref(), Some("t"));
    assert_eq!(mtls_rows[0][3].as_deref(), Some("/CN=pgarbor-test-ca"));

    // 4. Untrusted client cert is rejected during handshake
    let mut tcp = TcpStream::connect(addr).expect("tcp");
    tcp.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    assert_eq!(send_ssl_request(&mut tcp), b'S');
    let name = ServerName::try_from("localhost".to_string()).expect("name");
    let mut bad_conn = ClientConnection::new(
        client_config(&certs.ca_pem, Some((&certs.other_client_cert_pem, &certs.other_client_key_pem))),
        name,
    )
    .expect("bad client conn");
    let mut err_seen = false;
    while bad_conn.is_handshaking() {
        if bad_conn.complete_io(&mut tcp).is_err() {
            err_seen = true;
            break;
        }
    }
    if !err_seen {
        // Server alert may arrive on first post-handshake read (TLS 1.3).
        let mut s = StreamOwned::new(bad_conn, tcp);
        s.write_all(&startup_packet("postgres", "postgres")).ok();
        let mut buf = [0u8; 16];
        err_seen = s.read(&mut buf).is_err();
    }
    assert!(err_seen, "untrusted client certificate must be rejected");

    // 5. GSSENCRequest is still answered 'N' when TLS is enabled
    let mut gss = TcpStream::connect(addr).expect("gss tcp");
    gss.write_all(&8u32.to_be_bytes()).expect("len");
    gss.write_all(&80_877_104u32.to_be_bytes()).expect("GSSENCRequest");
    let mut gss_ans = [0u8; 1];
    gss.read_exact(&mut gss_ans).expect("gss answer");
    assert_eq!(gss_ans, [b'N']);

    server.shutdown().expect("shutdown");
}

#[test]
fn tls_required_and_hba_hostssl_hostnossl_rules() {
    let certs = generate_certs();
    let (dir, cert_path, key_path, _ca_path) = write_pem_files(&certs);

    // ServerConfig::Required refuses plaintext TCP connections at TLS negotiation.
    let db = Database::in_memory().expect("db");
    let mut req_cfg = ServerConfig::loopback("main");
    req_cfg.require_tls(&cert_path, &key_path, "TLSv1.2").expect("require tls");
    let req_server = Server::start(db, req_cfg).expect("server");
    let req_addr = req_server.tcp_addr().expect("addr");
    let mut plain = TcpStream::connect(req_addr).expect("plain");
    plain.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    plain.write_all(&startup_packet("postgres", "postgres")).expect("startup");
    let mut probe = [0u8; 5];
    assert!(matches!(plain.read(&mut probe), Ok(0) | Err(_)), "plaintext must fail under Required");
    req_server.shutdown().expect("shutdown");

    // pg_hba.conf hostssl accepts TLS and rejects plaintext when hostnossl is rejected.
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(
        &hba_path,
        "hostssl all all all trust\nhostnossl all all all reject\n",
    )
    .expect("write hba");
    let hba = Rules::load(&hba_path).expect("load hba");
    let db2 = Database::in_memory().expect("db2");
    let mut hba_cfg = ServerConfig::loopback("main").with_hba(hba);
    hba_cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", None).expect("opt tls");
    let hba_server = Server::start(db2, hba_cfg).expect("hba server");
    let hba_addr = hba_server.tcp_addr().expect("addr");

    let mut plain2 = TcpStream::connect(hba_addr).expect("plain2");
    plain2.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    plain2.write_all(&startup_packet("postgres", "postgres")).expect("startup");
    let (_, body) = read_until_ready_or_error(&mut plain2).expect_err("hostnossl reject");
    assert_eq!(error_code(&body).as_deref(), Some("28000"));

    let mut tls2 = tls_connect(hba_addr, "localhost", &certs.ca_pem, None);
    tls2.write_all(&startup_packet("postgres", "postgres")).expect("tls startup");
    tls2.flush().expect("flush");
    read_until_ready_or_error(&mut tls2).expect("hostssl trust");

    hba_server.shutdown().expect("shutdown");
}

#[test]
fn tls_validation_and_mitm_buffer_check() {
    let mut cfg = ServerConfig::loopback("main");
    cfg.tls = TlsPolicy::Required;
    assert_eq!(cfg.validate().unwrap_err().sqlstate.code(), "22023");

    let certs = generate_certs();
    let (_dir, cert_path, key_path, _ca_path) = write_pem_files(&certs);
    let db = Database::in_memory().expect("db");
    let mut srv_cfg = ServerConfig::loopback("main");
    srv_cfg.enable_optional_tls(&cert_path, &key_path, "TLSv1.2", None).expect("opt tls");
    let server = Server::start(db, srv_cfg).expect("server");
    let addr = server.tcp_addr().expect("addr");

    // Pipeline trailing unencrypted bytes right after SSLRequest (MITM injection attempt).
    let mut tcp = TcpStream::connect(addr).expect("tcp");
    tcp.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    let mut buf = Vec::new();
    buf.extend_from_slice(&8u32.to_be_bytes());
    buf.extend_from_slice(&80_877_103u32.to_be_bytes());
    buf.extend_from_slice(b"INJECTED");
    tcp.write_all(&buf).expect("write pipelined");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("ssl answer");
    assert_eq!(ans, [b'S']);
    // Server runs rustls handshake directly on the socket, so injected plaintext gets a TLS alert or EOF/error.
    let mut reply = [0u8; 32];
    match tcp.read(&mut reply) {
        Ok(0) | Err(_) => {}
        Ok(n) => assert_eq!(reply[0], 0x15, "expected TLS alert for injected plaintext, got {:?}", &reply[..n]),
    }

    server.shutdown().expect("shutdown");
}

#[test]
fn tls_require_client_cert_rejects_missing_cert() {
    let certs = generate_certs();
    let (_dir, cert_path, key_path, ca_path) = write_pem_files(&certs);
    let db = Database::in_memory().expect("db");
    let mut srv_cfg = ServerConfig::loopback("main");
    srv_cfg.auth = pgarbor_wire::AuthPolicy::Cert;
    srv_cfg
        .require_mutual_tls(&cert_path, &key_path, "TLSv1.2", &ca_path, ClientCert::VerifyFull)
        .expect("mtls");
    let server = Server::start(db, srv_cfg).expect("server");
    let addr = server.tcp_addr().expect("addr");

    let mut tcp = TcpStream::connect(addr).expect("tcp");
    tcp.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    assert_eq!(send_ssl_request(&mut tcp), b'S');
    let name = ServerName::try_from("localhost".to_string()).expect("name");
    let mut conn = ClientConnection::new(client_config(&certs.ca_pem, None), name).expect("conn");
    let mut rejected = false;
    while conn.is_handshaking() {
        if conn.complete_io(&mut tcp).is_err() {
            rejected = true;
            break;
        }
    }
    if !rejected {
        let mut s = StreamOwned::new(conn, tcp);
        s.write_all(&startup_packet("postgres", "postgres")).ok();
        let mut buf = [0u8; 16];
        rejected = s.read(&mut buf).is_err();
    }
    assert!(rejected, "missing client cert must be rejected when require_client_cert=true");

    server.shutdown().expect("shutdown");
}
