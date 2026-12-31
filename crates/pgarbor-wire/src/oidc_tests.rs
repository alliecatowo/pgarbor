// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Unit and live loopback wire E2E tests for OIDC HS256 authentication.
use super::*;
use crate::config::{AuthPolicy, ServerConfig};
use crate::hba::Rules;
use crate::ident::IdentMaps;
use crate::server::Server;
use crate::transport::PeerInfo;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ISSUER: &str = "https://idp.pgarbor.test";
const AUDIENCE: &str = "pgarbor-wire";
const SECRET: &[u8] = b"wave45-oidc-hs256-test-signing-key";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix clock")
        .as_secs() as i64
}

fn sign_token(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes()),
    );
    let sig = pgarbor_common::crypto::hmac_sha256(secret, input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
}

fn valid_token_for(sub: &str, exp_offset_secs: i64) -> String {
    let now = now_secs();
    let payload = format!(
        r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"{sub}","iat":{},"exp":{}}}"#,
        now - 10,
        now + exp_offset_secs,
    );
    sign_token(r#"{"alg":"HS256","typ":"JWT"}"#, &payload, SECRET)
}

fn oidc_auth() -> OidcAuth {
    OidcAuth::hs256(ISSUER, AUDIENCE, SECRET).expect("hs256 oidc auth")
}

fn write_startup(stream: &mut impl Write, user: &str, db: &str) {
    let mut body = 196608u32.to_be_bytes().to_vec();
    body.extend_from_slice(format!("user\0{user}\0database\0{db}\0\0").as_bytes());
    let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    pkt.extend(body);
    stream.write_all(&pkt).expect("write startup");
    stream.flush().expect("flush startup");
}

fn write_frame(stream: &mut impl Write, tag: u8, body: &[u8]) {
    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(tag);
    pkt.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    pkt.extend_from_slice(body);
    stream.write_all(&pkt).expect("write frame");
    stream.flush().expect("flush frame");
}

fn read_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read hdr");
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read body");
    (hdr[0], body)
}

fn read_until_ready(stream: &mut impl Read) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let f = read_frame(stream);
        let done = f.0 == b'Z';
        out.push(f);
        if done {
            return out;
        }
    }
}

fn error_sqlstate(body: &[u8]) -> Option<&str> {
    let mut pos = 0;
    while pos < body.len() {
        let code = body[pos];
        pos += 1;
        if code == 0 {
            break;
        }
        let end = body[pos..].iter().position(|&b| b == 0)? + pos;
        let val = std::str::from_utf8(&body[pos..end]).ok()?;
        pos = end + 1;
        if code == b'C' {
            return Some(val);
        }
    }
    None
}

fn tls_connect(addr: SocketAddr, ca_pem: &str) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    let mut tcp = TcpStream::connect(addr).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(3))).expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(3))).expect("write timeout");
    // PostgreSQL SSLRequest
    tcp.write_all(&8u32.to_be_bytes()).expect("ssl len");
    tcp.write_all(&80877103u32.to_be_bytes()).expect("ssl code");
    tcp.flush().expect("flush ssl");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("ssl reply");
    assert_eq!(ans[0], b'S', "server must accept SSLRequest");

    let mut roots = rustls::RootCertStore::empty();
    let ca_der = CertificateDer::from_pem_slice(ca_pem.as_bytes()).expect("ca der");
    roots.add(ca_der).expect("add ca");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from("localhost").expect("server name");
    let conn = rustls::ClientConnection::new(Arc::new(cfg), server_name).expect("tls conn");
    rustls::StreamOwned::new(conn, tcp)
}

fn write_test_tls_certs(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
    use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, SanType};
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "pgarbor-oidc-ca");
    ca_params.distinguished_name = ca_dn;
    let ca_key = KeyPair::generate().expect("ca key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("ca cert");

    let mut srv_params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    srv_params.subject_alt_names.push(SanType::IpAddress("127.0.0.1".parse().expect("ip")));
    let mut srv_dn = DistinguishedName::new();
    srv_dn.push(DnType::CommonName, "localhost");
    srv_params.distinguished_name = srv_dn;
    let srv_key = KeyPair::generate().expect("srv key");
    let srv_cert = srv_params.signed_by(&srv_key, &ca_cert, &ca_key).expect("srv cert");

    let cert_path = dir.join("server.crt");
    let key_path = dir.join("server.key");
    std::fs::write(&cert_path, srv_cert.pem()).expect("write cert");
    std::fs::write(&key_path, srv_key.serialize_pem()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
    (cert_path, key_path, ca_cert.pem())
}

fn seed_db() -> pgarbor::Database {
    let db = pgarbor::Database::in_memory().expect("db");
    let mut s = db.session("main", Default::default()).expect("seed session");
    s.simple_query(
        "CREATE ROLE alice LOGIN; \
         CREATE ROLE bob LOGIN; \
         CREATE ROLE expired_user LOGIN VALID UNTIL '2000-01-01 00:00:00+00';",
    )
    .expect("create roles");
    s.close();
    db
}

fn oidc_wire_exchange(stream: &mut (impl Read + Write), user: &str, token: &str) -> Result<Vec<(u8, Vec<u8>)>> {
    write_startup(stream, user, "postgres");
    let (tag, body) = read_frame(stream);
    assert_eq!(tag, b'R', "expected AuthenticationCleartextPassword, got {tag}: {body:?}");
    assert_eq!(body, 3i32.to_be_bytes(), "expected R 3 cleartext password request");
    let mut pw = token.as_bytes().to_vec();
    pw.push(0);
    write_frame(stream, b'p', &pw);
    let (tag, body) = read_frame(stream);
    if tag == b'E' {
        return Err(PgError::new(
            SqlState::INVALID_PASSWORD,
            error_sqlstate(&body).unwrap_or("unknown").to_owned(),
        ));
    }
    assert_eq!(tag, b'R', "expected AuthenticationOk");
    assert_eq!(body, 0i32.to_be_bytes());
    Ok(read_until_ready(stream))
}

#[test]
fn oidc_auth_wrapper_config_and_hba_validation() {
    assert_eq!(AuthPolicy::parse("oidc"), Some(AuthPolicy::Oidc));
    assert_eq!(AuthPolicy::parse("OIDC"), Some(AuthPolicy::Oidc));
    assert_eq!(AuthPolicy::Oidc.as_str(), "oidc");

    assert!(OidcAuth::hs256("", AUDIENCE, SECRET).is_err());
    assert!(OidcAuth::hs256(ISSUER, "", SECRET).is_err());
    assert!(OidcAuth::hs256(ISSUER, AUDIENCE, Vec::<u8>::new()).is_err());

    let auth = oidc_auth();
    assert!(!format!("{auth:?}").contains("wave45-oidc-hs256"));
    let tok = valid_token_for("alice", 300);
    let (_claims, role) = auth.verify_now(&tok).expect("valid token");
    assert_eq!(role, "alice");

    // Listener-wide OIDC requires oidc config and TLS on TCP listeners.
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Oidc;
    assert!(cfg.validate().is_err(), "missing oidc config must fail");
    cfg.oidc = Some(auth.clone());
    assert!(cfg.validate().is_err(), "unencrypted TCP oidc must fail");

    // Unix-only listener-wide OIDC is permitted without TLS.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut unix_cfg = ServerConfig::loopback("main");
    unix_cfg.listen = vec![crate::config::ListenAddr::Unix { dir: dir.path().to_path_buf(), port: 54321 }];
    unix_cfg.auth = AuthPolicy::Oidc;
    unix_cfg.oidc = Some(auth.clone());
    assert!(unix_cfg.validate().is_ok());

    // HBA: only hostssl and local allowed; map= supported; host/hostnossl rejected.
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(
        &hba_path,
        "local all all oidc map=corp\nhostssl all all 127.0.0.1/32 oidc map=corp\n",
    )
    .expect("write hba");
    let rules = Rules::load(&hba_path).expect("load hba");
    assert!(rules.needs_oidc());
    let local = PeerInfo { addr: None, is_unix: true };
    let v4 = PeerInfo { addr: Some("127.0.0.1:50000".parse().expect("addr")), is_unix: false };
    assert_eq!(
        rules.select_match(&local, false, "postgres", "alice", false, |_| false).expect("local").policy,
        AuthPolicy::Oidc
    );
    assert_eq!(
        rules.select_match(&v4, true, "postgres", "alice", false, |_| false).expect("hostssl").map.as_deref(),
        Some("corp")
    );
    assert!(rules.select_match(&v4, false, "postgres", "alice", false, |_| false).is_err());

    // HBA config with oidc rule requires ServerConfig::oidc (validate and reload_hba).
    let no_oidc_cfg = ServerConfig::loopback("main").with_hba(rules.clone());
    assert!(no_oidc_cfg.validate().is_err());
    let empty_hba_path = dir.path().join("empty.conf");
    std::fs::write(&empty_hba_path, "local all all trust\n").expect("write trust hba");
    let trust_rules = Rules::load(&empty_hba_path).expect("load trust hba");
    let reload_cfg = ServerConfig::loopback("main").with_hba(trust_rules);
    assert!(reload_cfg.reload_hba(rules).is_err(), "reload_hba must fail without oidc config");

    for bad in [
        "host all all 127.0.0.1/32 oidc",
        "hostnossl all all 127.0.0.1/32 oidc",
    ] {
        let p = dir.path().join("bad.conf");
        std::fs::write(&p, format!("{bad}\n")).expect("write bad hba");
        assert!(Rules::load(&p).is_err(), "must reject: {bad}");
    }
}

#[test]
fn auth_fails_closed_on_unencrypted_tcp_and_bad_tokens() {
    let db = seed_db();
    let dir = tempfile::tempdir().expect("tempdir");

    // Unencrypted TCP connection fails closed even if auth::authenticate is called directly.
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = AuthPolicy::Oidc;
    cfg.oidc = Some(oidc_auth());
    let server = Server::start(db.clone(), ServerConfig::loopback("main")).expect("start helper");
    let _ = server.shutdown();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cli = TcpStream::connect(addr).expect("connect");
    cli.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (srv, _) = listener.accept().expect("accept");
    let shared = crate::shared::Shared::new(db.clone(), cfg.clone());
    let mut io = crate::conn_io::ConnIo::new(crate::transport::Stream::Tcp(srv), 1, &cfg).expect("io");
    let startup = crate::startup_flow::StartupInfo {
        user: "alice".into(),
        database: "postgres".into(),
        application_name: String::new(),
        minor: 0,
        cancel_key_len: 32,
        startup_gucs: vec![],
        command_line_gucs: vec![],
        replication: crate::repl_proto::ReplicationMode::False,
        requested_branch: None,
    };
    let err = crate::auth::authenticate(
        &mut io,
        &shared,
        &startup,
        std::time::Instant::now() + Duration::from_secs(5),
    )
    .expect_err("plain tcp oidc must fail");
    match err {
        crate::error::WireError::Pg(pg) => assert_eq!(pg.sqlstate.code(), "28000"),
        other => panic!("expected 28000 error, got {other:?}"),
    }

    // Check missing oidc config fails closed in authenticate() too.
    let mut no_cfg = ServerConfig::loopback("main");
    no_cfg.auth = AuthPolicy::Oidc;
    let shared_no = crate::shared::Shared::new(db.clone(), no_cfg.clone());
    let (stream, _out) = crate::transport::scripted(Vec::new());
    let mut io_no = crate::conn_io::ConnIo::new(stream, 2, &no_cfg).expect("io");
    let err = crate::auth::authenticate(
        &mut io_no,
        &shared_no,
        &startup,
        std::time::Instant::now() + Duration::from_secs(5),
    )
    .expect_err("missing oidc must fail");
    match err {
        crate::error::WireError::Pg(pg) => assert_eq!(pg.sqlstate.code(), "28000"),
        other => panic!("expected 28000 error, got {other:?}"),
    }

    // Live TLS E2E checks all fail-closed token cases + valid auth + map= binding.
    let (cert_path, key_path, ca_pem) = write_test_tls_certs(dir.path());
    let hba_path = dir.path().join("pg_hba.conf");
    let ident_path = dir.path().join("pg_ident.conf");
    std::fs::write(
        &hba_path,
        "hostssl all alice 127.0.0.1/32 oidc\n\
         hostssl all bob 127.0.0.1/32 oidc map=corp\n\
         hostssl all expired_user 127.0.0.1/32 oidc\n\
         hostssl all ghost 127.0.0.1/32 oidc\n",
    )
    .expect("write hba");
    std::fs::write(&ident_path, "corp bob@idp.pgarbor.test bob\n").expect("write ident");
    let rules = Rules::load(&hba_path)
        .expect("load hba")
        .with_ident_maps(IdentMaps::load(&ident_path).expect("load ident"));

    let mut tls_cfg = ServerConfig::loopback("main");
    tls_cfg.require_tls(&cert_path, &key_path, "TLSv1.3").expect("tls");
    tls_cfg.hba = Some(Arc::new(std::sync::RwLock::new(rules)));
    tls_cfg.oidc = Some(oidc_auth());
    let tls_server = Server::start(db, tls_cfg).expect("start tls server");
    let tls_addr = tls_server.tcp_addr().expect("tls addr");

    // 1. Valid direct sub match succeeds and executes query.
    let mut s = tls_connect(tls_addr, &ca_pem);
    let ready = oidc_wire_exchange(&mut s, "alice", &valid_token_for("alice", 300)).expect("alice ok");
    assert_eq!(ready.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
    write_frame(&mut s, b'Q', b"SELECT current_user\0");
    let q = read_until_ready(&mut s);
    assert!(q.iter().any(|(t, b)| *t == b'D' && b.windows(5).any(|w| w == b"alice")), "{q:?}");
    write_frame(&mut s, b'X', b"");

    // 2. Valid mapped identity via pg_ident.conf succeeds; unmapped identity rejected.
    let mut s = tls_connect(tls_addr, &ca_pem);
    oidc_wire_exchange(&mut s, "bob", &valid_token_for("bob@idp.pgarbor.test", 300)).expect("mapped bob ok");
    write_frame(&mut s, b'X', b"");
    let mut s = tls_connect(tls_addr, &ca_pem);
    assert!(oidc_wire_exchange(&mut s, "bob", &valid_token_for("mallory@idp.pgarbor.test", 300)).is_err());

    // 3. Fail-closed token rejection cases.
    let now = now_secs();
    let bad_cases = [
        ("alice", String::new()),
        ("alice", valid_token_for("bob", 300)), // wrong identity
        ("alice", valid_token_for("alice", -300)), // expired
        ("alice", sign_token(r#"{"alg":"none"}"#, &format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300), SECRET)),
        ("alice", sign_token(r#"{"alg":"HS256"}"#, &format!(r#"{{"iss":"https://evil","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300), SECRET)),
        ("alice", sign_token(r#"{"alg":"HS256"}"#, &format!(r#"{{"iss":"{ISSUER}","aud":"wrong-aud","sub":"alice","exp":{}}}"#, now + 300), SECRET)),
        ("alice", sign_token(r#"{"alg":"HS256"}"#, &format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300), b"wrong-secret")),
        ("alice", sign_token(r#"{"alg":"RS256"}"#, &format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300), SECRET)),
        ("expired_user", valid_token_for("expired_user", 300)), // role VALID UNTIL expired
        ("ghost", valid_token_for("ghost", 300)), // nonexistent DB role
    ];
    for (user, tok) in bad_cases {
        let mut s = tls_connect(tls_addr, &ca_pem);
        assert!(oidc_wire_exchange(&mut s, user, &tok).is_err(), "expected failure for user={user}");
    }

    tls_server.shutdown().expect("shutdown tls server");
}

#[cfg(unix)]
#[test]
fn unix_local_oidc_live_e2e() {
    use std::os::unix::net::UnixStream;
    let db = seed_db();
    let dir = tempfile::tempdir().expect("tempdir");
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(&hba_path, "local all all oidc\n").expect("write hba");
    let mut cfg = ServerConfig::loopback("main");
    cfg.listen = vec![crate::config::ListenAddr::Unix { dir: dir.path().to_path_buf(), port: 54322 }];
    cfg.hba = Some(Arc::new(std::sync::RwLock::new(Rules::load(&hba_path).expect("load hba"))));
    cfg.oidc = Some(oidc_auth());
    let server = Server::start(db, cfg).expect("start unix server");
    let sock_path = dir.path().join(".s.PGSQL.54322");

    let mut s = UnixStream::connect(&sock_path).expect("unix connect");
    s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
    oidc_wire_exchange(&mut s, "alice", &valid_token_for("alice", 300)).expect("local oidc ok");
    write_frame(&mut s, b'X', b"");

    let mut s = UnixStream::connect(&sock_path).expect("unix connect");
    s.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
    assert!(oidc_wire_exchange(&mut s, "alice", &valid_token_for("bob", 300)).is_err());

    server.shutdown().expect("shutdown unix server");
}

#[test]
fn allowed_roles_enforced_against_mapped_pg_role() {
    let db = seed_db();
    let dir = tempfile::tempdir().expect("tempdir");
    let hba_path = dir.path().join("pg_hba.conf");
    let ident_path = dir.path().join("pg_ident.conf");
    std::fs::write(
        &hba_path,
        "local all postgres oidc map=corp\nlocal all bob oidc map=corp\n",
    )
    .expect("write hba");
    std::fs::write(
        &ident_path,
        "corp bob@idp.test postgres\ncorp bob@idp.test bob\n",
    )
    .expect("write ident");
    let rules = Rules::load(&hba_path)
        .expect("load hba")
        .with_ident_maps(IdentMaps::load(&ident_path).expect("load ident"));

    // (a) allowed_roles = ["bob@idp.test"] must NOT bypass into postgres via map=.
    let cfg_a = OidcConfig::new(ISSUER, AUDIENCE).with_allowed_roles(["bob@idp.test"]);
    let auth_a = OidcAuth::hs256_with_config(cfg_a, SECRET).expect("auth a");
    let mut s_cfg_a = ServerConfig::loopback("main");
    s_cfg_a.listen = vec![crate::config::ListenAddr::Unix { dir: dir.path().to_path_buf(), port: 54323 }];
    s_cfg_a.hba = Some(Arc::new(std::sync::RwLock::new(rules.clone())));
    s_cfg_a.oidc = Some(auth_a);
    let srv_a = Server::start(db.clone(), s_cfg_a).expect("start srv_a");
    let mut sock = std::os::unix::net::UnixStream::connect(dir.path().join(".s.PGSQL.54323")).expect("connect a");
    sock.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
    assert!(oidc_wire_exchange(&mut sock, "postgres", &valid_token_for("bob@idp.test", 300)).is_err());
    srv_a.shutdown().expect("shutdown srv_a");

    // (b) allowed_roles = ["bob"] succeeds when bob@idp.test maps to bob.
    let cfg_b = OidcConfig::new(ISSUER, AUDIENCE).with_allowed_roles(["bob"]);
    let auth_b = OidcAuth::hs256_with_config(cfg_b, SECRET).expect("auth b");
    let mut s_cfg_b = ServerConfig::loopback("main");
    s_cfg_b.listen = vec![crate::config::ListenAddr::Unix { dir: dir.path().to_path_buf(), port: 54324 }];
    s_cfg_b.hba = Some(Arc::new(std::sync::RwLock::new(rules)));
    s_cfg_b.oidc = Some(auth_b);
    let srv_b = Server::start(db, s_cfg_b).expect("start srv_b");
    let mut sock = std::os::unix::net::UnixStream::connect(dir.path().join(".s.PGSQL.54324")).expect("connect b");
    sock.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
    oidc_wire_exchange(&mut sock, "bob", &valid_token_for("bob@idp.test", 300)).expect("mapped bob allowed");
    write_frame(&mut sock, b'X', b"");
    srv_b.shutdown().expect("shutdown srv_b");
}

#[test]
fn rejects_crit_b64_control_escapes_bad_hex_and_untrimmed_claims() {
    let verifier = Hs256Verifier::new(SECRET).expect("verifier");
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let ok_payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    // RFC 7515 "crit" and RFC 7797 "b64" header parameters must be rejected when present.
    for hdr in [
        r#"{"alg":"HS256","crit":["exp"]}"#,
        r#"{"alg":"HS256","crit":[]}"#,
        r#"{"alg":"HS256","crit":null}"#,
        r#"{"alg":"HS256","b64":false}"#,
        r#"{"alg":"HS256","b64":true}"#,
        r#"{"alg":"HS256","b64":null}"#,
    ] {
        let tok = sign_token(hdr, &ok_payload, SECRET);
        assert!(cfg.verify_token(&tok, &verifier, now).is_err(), "must reject hdr={hdr}");
    }

    // \b/\f/\n/\r/\t escapes and invalid \u+041 hex escape must be rejected.
    for esc in [r"\b", r"\f", r"\n", r"\r", r"\t", r"\u+041", r"\u-041", r"\u004g"] {
        let bad = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"a{esc}b","exp":{}}}"#, now + 300);
        let tok = sign_token(r#"{"alg":"HS256"}"#, &bad, SECRET);
        assert!(cfg.verify_token(&tok, &verifier, now).is_err(), "must reject esc={esc}");
    }

    // Leading/trailing whitespace and control chars on non-empty claims rejected before trimming.
    for bad_sub in [" alice", "alice ", " alice ", "alice\u{007f}", "alice\n", "\t"] {
        let claims = OidcClaims {
            iss: ISSUER.into(),
            aud: vec![AUDIENCE.into()],
            sub: Some(bad_sub.into()),
            preferred_username: None,
            email: None,
            email_verified: None,
            exp: now + 300,
            nbf: None,
            iat: None,
            extra: BTreeMap::new(),
        };
        assert!(cfg.resolve_role(&claims).is_err(), "must reject sub={bad_sub:?}");
    }
}

#[path = "oidc_tests_more.rs"]
mod more;

use more::{
    gen_p256_pair, sign_es256, sign_rs256, TEST_RSA_A_E, TEST_RSA_A_N, TEST_RSA_A_PRIV_PKCS8_B64,
    TEST_RSA_B_E, TEST_RSA_B_N, TEST_RSA_B_PRIV_PKCS8_B64,
};

#[path = "oidc_tests_unit.rs"]
mod unit;
