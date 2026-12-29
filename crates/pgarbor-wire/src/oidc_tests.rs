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

// Throwaway test-only RSA fixtures (never used outside unit/wire tests).
const TEST_RSA_A_PRIV_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDlScJVaRYkCnlNSx8lMpQ+e2lY5Shpet1K0WkrAnYVxzzSwhqnqvvkQCsot62PVLP1jqdT07zbk8tkMifb3TPjdznlNsiDN1CwHW2kbS5/WH8xVTePfuBBHkFyIu4nmUvlnz3yrql333DIKEHb1xcZjdwXGOW70AgterlUkClfaHCC4ClTs4zfw9SJlxvJ9tRCfw3FLvDepNuH4prOrSmBcpX0BIVq1T+osWoZ7VggmACmeExq/AMG5IvOp/Dijh3kvAEUecw55DIy+wSWKgZHKsgYbjcVYIvotQ2fi0elvK96tUXkANYiyEBN46rsxs77UMhOfP8b+C0CRSwXrt8lAgMBAAECggEABQSIAZexVows7jMYDsrvkZQT0LbOTpigu4cGEF0XOamViPgBROzdL4Tz+aOJyc3M7mSQmg+gXdHH+eMn5vJztNhvTOo8Mxrq/VLd8ZY64t1ZIAd0YtCGlp/TemyNqt76jGwStMfiIrxu2s9LhnflJB441DL4SOCBluhm1XuEj3dObvaMi4EGAYHCqBSaHUcO3Zjb+zxyJX79V1BzFcQE7JAbZo3ePf/EBH9hbv7ENP2nqH/e+hfPoZT/1ZKEnpJGfYIoSVNkcPOSp/lfXo/mINPtZqPL5eyH6gR66suvVh3EXTHT5fgMNzn4smsA3RpxvqTpax2uHdaBZNCAEfPXIQKBgQD3iziwiTx5czh65Hvi7h2woE9sTUEr/gq0FtlKT4klcZki1m3WNu8nX9aHN7+YZcbZ4a9RuxqofhPsBqVNsIAxdmxlPtwYoqS3OSiv8CCo3Rhkkfvg9v+8mkZw+MADEzqXs8ZYF4hZ//pPjLqkkyGmSJvh2SeWB60Du5th+4r6iQKBgQDtHuQR7n3Nrg8EEPqzb6X9/x/2ancbh6++3BCPwM8SM7jBbdQWgS+9WNlBokbhgks8BJeqMQHIPWB0MouwUSGwoyxWtKbGahX17xIr0fhkPvkJf06l68BVndQUxCyYrgOPYHEkvZf5do6x485w5Mgr5SzpBhOuot9zXdC47dqovQKBgHGf4/uUYr/UlX5DVmJJrjMewpYRt/J7f2o+eqrTaz5WsFX/WxdSy9+k7BHREw7e2LG2GAVJ/uiMRpS2UDYi6BTMKOEoQ1rDfRvlDroDXNpl8gZnw9f1SFnH7sF4TJqcvu5XRJm24418I+dTz3AvYOi0t2iphrQk/dOSz7XgAmERAoGBAKyBMq8Q8Bj4LhhpOdncucgFGP2uCqTOm76gXrQWMw8s7ZZbDlao+VApGTU0l5hrr8wkEypPqNpCPK+MLi/Bdl8I9rLFjib++qcGnBOhF7HmVkrggRkYX75pqebJqSASSKjAIs/11mA4LiugbYmYB0BX48pLD3qXJzTI5ZYEBHWJAoGBAK1bEpo40VKrPiODn95tM5ZfF+NIWsjdeAO/esXZmgFw3Cfdl881C7x1i9rRkXxItub93IbntKp2294yC7EVBdeOs6jsyzh8NCN6hPYDNL1z6r1bIu+4fT4o15sU7fHybbdC6iikAj+OsrQn4t01raCFCHp+g8RDmAdG/t82JSy8";
const TEST_RSA_A_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA5UnCVWkWJAp5TUsfJTKU\nPntpWOUoaXrdStFpKwJ2Fcc80sIap6r75EArKLetj1Sz9Y6nU9O825PLZDIn290z\n43c55TbIgzdQsB1tpG0uf1h/MVU3j37gQR5BciLuJ5lL5Z898q6pd99wyChB29cX\nGY3cFxjlu9AILXq5VJApX2hwguApU7OM38PUiZcbyfbUQn8NxS7w3qTbh+Kazq0p\ngXKV9ASFatU/qLFqGe1YIJgApnhMavwDBuSLzqfw4o4d5LwBFHnMOeQyMvsElioG\nRyrIGG43FWCL6LUNn4tHpbyverVF5ADWIshATeOq7MbO+1DITnz/G/gtAkUsF67f\nJQIDAQAB\n-----END PUBLIC KEY-----\n";
const TEST_RSA_A_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIC5jCCAc6gAwIBAgIUQk9ThoMNSeQ17DmIekz70tNTXvowDQYJKoZIhvcNAQEL\nBQAwEzERMA8GA1UEAwwIdGVzdC1yc2EwHhcNMjYxMjI5MTMyNzEwWhcNMzYxMjI2\nMTMyNzEwWjATMREwDwYDVQQDDAh0ZXN0LXJzYTCCASIwDQYJKoZIhvcNAQEBBQAD\nggEPADCCAQoCggEBAOVJwlVpFiQKeU1LHyUylD57aVjlKGl63UrRaSsCdhXHPNLC\nGqeq++RAKyi3rY9Us/WOp1PTvNuTy2QyJ9vdM+N3OeU2yIM3ULAdbaRtLn9YfzFV\nN49+4EEeQXIi7ieZS+WfPfKuqXffcMgoQdvXFxmN3BcY5bvQCC16uVSQKV9ocILg\nKVOzjN/D1ImXG8n21EJ/DcUu8N6k24fims6tKYFylfQEhWrVP6ixahntWCCYAKZ4\nTGr8Awbki86n8OKOHeS8ARR5zDnkMjL7BJYqBkcqyBhuNxVgi+i1DZ+LR6W8r3q1\nReQA1iLIQE3jquzGzvtQyE58/xv4LQJFLBeu3yUCAwEAAaMyMDAwHQYDVR0OBBYE\nFDBaI58fuDpM9N3PgM3hWIh6QhuKMA8GA1UdEwEB/wQFMAMBAf8wDQYJKoZIhvcN\nAQELBQADggEBAJP9iHDKby4b29NCaXMcZlVrxjPgndhNwe6VvVCQ2brewHIlt+zh\nB1kN0upvGSBQZeTdscxoteP3EbnvMSjbhXNBhx3QwucHl5BG8FnXfrbOweOgLz4p\noYv1LNgFMgs+m1K4MRjguHRSKKbEgMbkoOCaEWoFszksdCxAzBA7B0sMvdNWHoH5\nkk4B3Py/CN+SgtqTcAKOFckwmMQ0gBRDuBkVNBaR6DSQsa/x/ss7wF/2H3tZdDMS\na7TAALgeW7slG1yzyQO66bIMee1EbbRRUQDoN7KEu15Oj1a7XXHfJY2YgqMwWAUO\nDBumHdRQAvXe11J4lx702MUipeS4sBhKGdA=\n-----END CERTIFICATE-----\n";
const TEST_RSA_A_N: &str = "5UnCVWkWJAp5TUsfJTKUPntpWOUoaXrdStFpKwJ2Fcc80sIap6r75EArKLetj1Sz9Y6nU9O825PLZDIn290z43c55TbIgzdQsB1tpG0uf1h_MVU3j37gQR5BciLuJ5lL5Z898q6pd99wyChB29cXGY3cFxjlu9AILXq5VJApX2hwguApU7OM38PUiZcbyfbUQn8NxS7w3qTbh-Kazq0pgXKV9ASFatU_qLFqGe1YIJgApnhMavwDBuSLzqfw4o4d5LwBFHnMOeQyMvsElioGRyrIGG43FWCL6LUNn4tHpbyverVF5ADWIshATeOq7MbO-1DITnz_G_gtAkUsF67fJQ";
const TEST_RSA_A_E: &str = "AQAB";

const TEST_RSA_B_PRIV_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDNbz+wlRmzU9M1YcUg5CpNENlLUa2Xlun2F9uO9Rl9BUV1EvRZv+PCghGgEJvzYwpSVFlAxloB+/V+I7g3O30cavCzENqiKEYOnY2cytkZA+4ywXXBQO4NKBW+nNZ5yG6XZvdYLYIr+2KFa5kraStimzFW6P6LacE88Ff1fs9M19Bya3INQsY2FCmoO8Zl/kBSL8y8wrBczN/5Sc0G5sk3BmU9GPdf7uyroTi/i89AttA688qK5+xYD9qMX9n1eYCj5Kll+PxznEz6BXmDmhgb72E9ZSx2Ilo5YVdK519209UKk+jBhLbht1Z3nI617E0Qe4+JElQqY+iHtxiTyPi9AgMBAAECggEAOKPEhpYFOPkSkXQ8Wn4t34OWtXp2hwX3yX74bOjMtzh91vJ75kbOr/EWlPAfXzJeRSa2WPKXHFbwb2+/uZKwQuaFKImsDetWrW7o/WK8CnaX9Ox73+Vb/MqhfCVXyMnnG90qsugRLLkph6mL2Hktmgk5yEGC9MMaoQeO6MOmugOD2HD137YiWt0jRc3p4P9Ss4Pdc9AX15ogEeLAC56LktGwdFLMFUxJL4ozNlhWTHbpqmr7Qhcu+vEt7WTz96IgjhTV5OOjzwrS78kjOlWBbZReKCLQCCyy6N6kX5l2VKdQwHPQhxzTDUgGxX+CpT8O9mbkBQ8qjNfg8QVQzSFcbQKBgQD1dPfse6R9pQGm7HesDEE7drbTYs4GRe4KPyra9kFN8UmGqszIDe/UwGmzPGlHuG6/qhyxyyQ86dc8lSnE8rY3GabPA2hSfbhS+vrTE+aTsGn6l0fed8JPmKYUppnmDVplfTKzGxmsiWkDO0ujVN9CZhtPufcL+Wr5LICQ/l2RUwKBgQDWQjJb63iYi2mOb92qlMXvUwqtYzpce1mInGYuzDFfbWPZOuDFqziCViL7SEmqjui6G8aYfGdk/ZWA9LDpqbAWSq3HqLBOHUv0hNBgmJRWSb9oe8ucL8EP6ylw02YrgELpcS10WBfJlPjK7tBJdR3tRlajLvbKflK4V/5FeEm7rwKBgQDPj9DS1h9b7DvAZvgvsdE7soCZslSb82h+m7nmnRTODzrouOggR8DF/MulOHGip3BnfTd0lV6Yb/mFjnFazQ+O+o8XQT9nek5zRS7zbUGvJCAKOwEYO9dBrcjLb7J2WlZVuhA0ardEMpJtnCey/2Mn5+YyfgRNyOVPvfUeJysCZwKBgQCo4mDjh4X1Z956Qb8OGFq0vFYsOYzlHO2D+xOoS5eXSphrwDcwWDggtFi6jU5TvHXBTOeLhnPRbPkNPtK8O97qk07LlDH0QK+AO7gsi9hQ86yGZR4nLJUXQRvXLSrZmy4i5+0WSeHmKSC6hOd1H3XJc6oS0pABKPV3DRUGGTy1TQKBgDNpAmAIcqZCSDLR6/Yxb0cGp/0i3qZwTmtr1Lxh/WrDiK9v8lbaDdA+BL2mP+mmfc9CY4pVnZrMDirxPzUFyEkOe2RpVIXslFMM1kPIUPcI4H+v0Xuz5riVx15f0gDAEtmpb0oLxA7DC6xcec7AMcesaeBFtVnn8hrPWdOeOdra";
const TEST_RSA_B_N: &str = "zW8_sJUZs1PTNWHFIOQqTRDZS1Gtl5bp9hfbjvUZfQVFdRL0Wb_jwoIRoBCb82MKUlRZQMZaAfv1fiO4Nzt9HGrwsxDaoihGDp2NnMrZGQPuMsF1wUDuDSgVvpzWechul2b3WC2CK_tihWuZK2krYpsxVuj-i2nBPPBX9X7PTNfQcmtyDULGNhQpqDvGZf5AUi_MvMKwXMzf-UnNBubJNwZlPRj3X-7sq6E4v4vPQLbQOvPKiufsWA_ajF_Z9XmAo-SpZfj8c5xM-gV5g5oYG-9hPWUsdiJaOWFXSudfdtPVCpPowYS24bdWd5yOtexNEHuPiRJUKmPoh7cYk8j4vQ";
const TEST_RSA_B_E: &str = "AQAB";

const TEST_RSA_1024_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDpwt4bHuvS+rg6Zn+94o+wvb3y\nlCYmTJqGaV3DrISdxbK5ekOchtMzqf/Q3WeFiBo1OHCjeFudTkn0azCMi4rFZbH+\ndst1K3C3LOKTzIElhCs5DlzbDQnzBrJ2qCrT1VpeCcNs6XOlXttPv1AMMEelBHra\nLMdGv3XAC/RgKdV7ZQIDAQAB\n-----END PUBLIC KEY-----\n";
const TEST_RSA_1024_N: &str = "6cLeGx7r0vq4OmZ_veKPsL298pQmJkyahmldw6yEncWyuXpDnIbTM6n_0N1nhYgaNThwo3hbnU5J9GswjIuKxWWx_nbLdStwtyzik8yBJYQrOQ5c2w0J8waydqgq09VaXgnDbOlzpV7bT79QDDBHpQR62izHRr91wAv0YCnVe2U";
const TEST_RSA_1024_E: &str = "AQAB";

fn sign_rs256(priv_pkcs8_b64: &str, header_json: &str, payload_json: &str) -> String {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let priv_der = base64::engine::general_purpose::STANDARD
        .decode(priv_pkcs8_b64.as_bytes())
        .expect("decode test rsa pkcs8");
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(priv_der)),
    )
    .expect("load test rsa signing key");
    let signer = signing_key
        .choose_scheme(&[rustls::SignatureScheme::RSA_PKCS1_SHA256])
        .expect("choose rsa pkcs1 sha256");
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes()),
    );
    let sig = signer.sign(input.as_bytes()).expect("sign rs256");
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig))
}

fn der_asn1_int_to_fixed32(input: &[u8]) -> (&[u8], [u8; 32]) {
    assert_eq!(input[0], 0x02, "expected ASN.1 INTEGER");
    let len = input[1] as usize;
    assert!(len < 0x80, "unexpected long DER len");
    let raw = &input[2..2 + len];
    let stripped = strip_leading_zeros(raw);
    assert!(stripped.len() <= 32, "P-256 scalar exceeds 32 bytes");
    let mut out = [0u8; 32];
    out[32 - stripped.len()..].copy_from_slice(stripped);
    (&input[2 + len..], out)
}

fn der_to_p1363_es256(der: &[u8]) -> [u8; 64] {
    assert_eq!(der[0], 0x30, "expected ASN.1 SEQUENCE");
    let seq_len = der[1] as usize;
    assert_eq!(seq_len + 2, der.len());
    let (rest, r) = der_asn1_int_to_fixed32(&der[2..]);
    let (end, s) = der_asn1_int_to_fixed32(rest);
    assert!(end.is_empty());
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&r);
    out[32..].copy_from_slice(&s);
    out
}

fn gen_p256_pair() -> (rcgen::KeyPair, String, String, String, String) {
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("p256 key");
    let pub_pem = kp.public_key_pem();
    let cert_params = rcgen::CertificateParams::new(vec!["idp.pgarbor.test".into()]).expect("cert params");
    let cert_pem = cert_params.self_signed(&kp).expect("self signed").pem();
    let raw = kp.public_key_raw();
    assert_eq!(raw.len(), 65);
    assert_eq!(raw[0], 0x04);
    let x = URL_SAFE_NO_PAD.encode(&raw[1..33]);
    let y = URL_SAFE_NO_PAD.encode(&raw[33..65]);
    (kp, pub_pem, cert_pem, x, y)
}

fn sign_es256(kp: &rcgen::KeyPair, header_json: &str, payload_json: &str) -> String {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(kp.serialized_der())),
    )
    .expect("load p256 signing key");
    let signer = signing_key
        .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
        .expect("choose ecdsa p256 sha256");
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes()),
    );
    let der_sig = signer.sign(input.as_bytes()).expect("sign es256");
    let p1363 = der_to_p1363_es256(&der_sig);
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(p1363))
}

#[test]
fn asymmetric_rs256_pem_cert_jwks_and_security_checks() {
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let spki_v = AsymmetricVerifier::from_pem(TEST_RSA_A_PUB_PEM.as_bytes(), Some("rsa-a".into())).expect("spki");
    let cert_v = AsymmetricVerifier::from_pem(TEST_RSA_A_CERT_PEM.as_bytes(), Some("rsa-a".into())).expect("cert");
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"RSA","use":"enc","kid":"enc-1","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}},
            {{"kty":"RSA","use":"sig","key_ops":["encrypt"],"kid":"no-verify","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}},
            {{"kty":"RSA","use":"sig","alg":"RS256","kid":"rsa-a","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},
            {{"kty":"RSA","use":"sig","key_ops":["verify"],"alg":"RS256","kid":"rsa-b","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}
        ]}}"#
    );
    let jwks_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("jwks");

    let tok_a = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-a"}"#, &payload);
    let tok_b = sign_rs256(TEST_RSA_B_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-b"}"#, &payload);
    let tok_no_kid = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT"}"#, &payload);

    assert_eq!(cfg.verify_token(&tok_a, &spki_v, now).expect("spki verify").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &cert_v, now).expect("cert verify").sub.as_deref(), Some("alice"));
    // Multi-key JWKS rotation selects by kid and rejects missing/unknown kid.
    assert_eq!(cfg.verify_token(&tok_a, &jwks_v, now).expect("jwks a").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &jwks_v, now).expect("jwks b").sub.as_deref(), Some("alice"));
    assert!(cfg.verify_token(&tok_no_kid, &jwks_v, now).is_err(), "multi-key JWKS must require kid");
    assert!(cfg.verify_token(&tok_b, &spki_v, now).is_err(), "wrong key/kid rejected");

    // Tampered payload rejected.
    let parts: Vec<&str> = tok_a.split('.').collect();
    let evil_p = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"postgres","exp":{}}}"#, now + 300);
    let tampered = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(evil_p.as_bytes()), parts[2]);
    assert!(cfg.verify_token(&tampered, &spki_v, now).is_err());

    // Algorithm confusion (HS256, ES256, RS384, none) rejected.
    assert!(!spki_v.supports_alg("ES256"));
    assert!(!spki_v.supports_alg("HS256"));
    assert!(!spki_v.supports_alg("RS384"));
    assert!(!spki_v.supports_alg("none"));
    let hs_confused = sign_token(r#"{"alg":"HS256","kid":"rsa-a"}"#, &payload, TEST_RSA_A_PUB_PEM.as_bytes());
    assert!(cfg.verify_token(&hs_confused, &spki_v, now).is_err());
    let es_confused = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"ES256","kid":"rsa-a"}"#, &payload);
    assert!(cfg.verify_token(&es_confused, &spki_v, now).is_err());
    let expired = sign_rs256(
        TEST_RSA_A_PRIV_PKCS8_B64,
        r#"{"alg":"RS256","kid":"rsa-a"}"#,
        &format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now - 120),
    );
    assert!(cfg.verify_token(&expired, &spki_v, now).is_err());

    // RSA < 2048-bit rejected in both PEM and JWKS.
    assert!(AsymmetricVerifier::from_pem(TEST_RSA_1024_PUB_PEM.as_bytes(), None).is_err());
    let jwks_1024 = format!(r#"{{"keys":[{{"kty":"RSA","kid":"weak","n":"{TEST_RSA_1024_N}","e":"{TEST_RSA_1024_E}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(jwks_1024.as_bytes(), None).is_err());

    // Duplicate kid, wrong alg, and leading-zero n rejected in JWKS.
    let dup_kid = format!(
        r#"{{"keys":[{{"kty":"RSA","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","kid":"k1","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_kid.as_bytes(), None).is_err());
    let bad_alg = format!(r#"{{"keys":[{{"kty":"RSA","alg":"RS384","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_alg.as_bytes(), None).is_err());
    let mut padded_n = vec![0u8];
    padded_n.extend_from_slice(&URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("n"));
    let padded_jwks = format!(r#"{{"keys":[{{"kty":"RSA","kid":"k1","n":"{}","e":"{TEST_RSA_A_E}"}}]}}"#, URL_SAFE_NO_PAD.encode(&padded_n));
    assert!(AsymmetricVerifier::from_jwks_json(padded_jwks.as_bytes(), None).is_err());
}

#[test]
fn asymmetric_es256_pem_cert_jwks_rotation_and_edge_cases() {
    let (kp_a, pem_a, cert_a, x_a, y_a) = gen_p256_pair();
    let (kp_b, _pem_b, _cert_b, x_b, y_b) = gen_p256_pair();
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let spki_v = AsymmetricVerifier::from_pem(pem_a.as_bytes(), Some("ec-a".into())).expect("ec spki");
    let cert_v = AsymmetricVerifier::from_pem(cert_a.as_bytes(), Some("ec-a".into())).expect("ec cert");
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-a","x":"{x_a}","y":"{y_a}"}},
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-b","x":"{x_b}","y":"{y_b}"}}
        ]}}"#
    );
    let jwks_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("ec jwks");
    let pinned_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some("ec-b".into())).expect("pinned");

    let tok_a = sign_es256(&kp_a, r#"{"alg":"ES256","typ":"JWT","kid":"ec-a"}"#, &payload);
    let tok_b = sign_es256(&kp_b, r#"{"alg":"ES256","typ":"JWT","kid":"ec-b"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_a, &spki_v, now).expect("ec spki ok").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &cert_v, now).expect("ec cert ok").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &jwks_v, now).expect("ec jwks a").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &jwks_v, now).expect("ec jwks b").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &pinned_v, now).expect("ec pinned b").sub.as_deref(), Some("alice"));
    assert!(cfg.verify_token(&tok_a, &pinned_v, now).is_err(), "pinned kid must reject other key");

    // Wrong curve (P-384) rejected in PEM and JWKS.
    let p384 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).expect("p384");
    assert!(AsymmetricVerifier::from_pem(p384.public_key_pem().as_bytes(), None).is_err());
    let p384_jwks = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-384","kid":"p384","x":"{x_a}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(p384_jwks.as_bytes(), None).is_err());

    // Wrong length x/y and wrong JWK alg rejected.
    let short_x = URL_SAFE_NO_PAD.encode([1u8; 31]);
    let bad_xy = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","kid":"k","x":"{short_x}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_xy.as_bytes(), None).is_err());
    let bad_alg = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","alg":"ES384","kid":"k","x":"{x_a}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_alg.as_bytes(), None).is_err());

    // Key-type / alg confusion rejected.
    assert!(!spki_v.supports_alg("RS256"));
    let rs_confused = sign_es256(&kp_a, r#"{"alg":"RS256","kid":"ec-a"}"#, &payload);
    assert!(cfg.verify_token(&rs_confused, &spki_v, now).is_err());

    // P1363 edge cases: wrong length and zero r/s rejected.
    assert!(p1363_to_der_es256(&[1u8; 63]).is_err());
    assert!(p1363_to_der_es256(&[1u8; 65]).is_err());
    let mut zero_r = [1u8; 64];
    zero_r[..32].fill(0);
    assert!(p1363_to_der_es256(&zero_r).is_err());
    let mut zero_s = [1u8; 64];
    zero_s[32..].fill(0);
    assert!(p1363_to_der_es256(&zero_s).is_err());
}

#[test]
fn asymmetric_rs256_and_es256_live_wire_tls_e2e() {
    let db = seed_db();
    let dir = tempfile::tempdir().expect("tempdir");
    let (cert_path, key_path, ca_pem) = write_test_tls_certs(dir.path());
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(&hba_path, "hostssl all alice 127.0.0.1/32 oidc\n").expect("write hba");
    let rules = Rules::load(&hba_path).expect("load hba");

    // Mixed JWKS containing both RS256 and ES256 keys.
    let (ec_kp, _ec_pem, _ec_cert, ec_x, ec_y) = gen_p256_pair();
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"RSA","use":"sig","alg":"RS256","kid":"rsa-live","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-live","x":"{ec_x}","y":"{ec_y}"}}
        ]}}"#
    );
    let verifier = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("mixed jwks");
    let oidc = OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(verifier)).expect("oidc");

    let mut tls_cfg = ServerConfig::loopback("main");
    tls_cfg.require_tls(&cert_path, &key_path, "TLSv1.3").expect("tls");
    tls_cfg.hba = Some(Arc::new(std::sync::RwLock::new(rules)));
    tls_cfg.oidc = Some(oidc);
    let server = Server::start(db, tls_cfg).expect("start server");
    let addr = server.tcp_addr().expect("addr");

    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","iat":{},"exp":{}}}"#, now - 5, now + 300);

    // RS256 live TLS auth succeeds.
    let rs_tok = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-live"}"#, &payload);
    let mut s = tls_connect(addr, &ca_pem);
    oidc_wire_exchange(&mut s, "alice", &rs_tok).expect("rs256 live ok");
    write_frame(&mut s, b'X', b"");

    // ES256 live TLS auth succeeds.
    let ec_tok = sign_es256(&ec_kp, r#"{"alg":"ES256","typ":"JWT","kid":"ec-live"}"#, &payload);
    let mut s = tls_connect(addr, &ca_pem);
    oidc_wire_exchange(&mut s, "alice", &ec_tok).expect("es256 live ok");
    write_frame(&mut s, b'X', b"");

    // HS256 alg-confusion token rejected over live TLS.
    let hs_tok = sign_token(r#"{"alg":"HS256","kid":"rsa-live"}"#, &payload, SECRET);
    let mut s = tls_connect(addr, &ca_pem);
    assert!(oidc_wire_exchange(&mut s, "alice", &hs_tok).is_err());

    server.shutdown().expect("shutdown");
}

// --- Core JWT/HS256 unit tests (moved from oidc.rs) ---


const UNIT_SECRET: &[u8] = b"super-secret-hs256-key-for-tests";
const NOW: i64 = 1_700_000_000;

fn sign_hs256(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes())
    );
    let sig = pgarbor_common::crypto::hmac_sha256(secret, input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
}

fn base_config() -> OidcConfig {
    OidcConfig::new("https://idp.example.com", "pgarbor")
}

#[test]
fn valid_hs256_token_with_string_and_array_aud() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let p1 = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"u-1","preferred_username":"alice","exp":{}}}"#, NOW + 300);
    let c1 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256","typ":"JWT"}"#, &p1, UNIT_SECRET), &verifier, NOW).expect("valid");
    assert_eq!(c1.iss, "https://idp.example.com");
    assert_eq!(c1.aud, vec!["pgarbor"]);
    assert_eq!(cfg.resolve_role(&c1).expect("role"), "alice");

    let p2 = format!(r#"{{"iss":"https://idp.example.com","aud":["other","pgarbor"],"sub":"u-2","exp":{}}}"#, NOW + 300);
    let c2 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p2, UNIT_SECRET), &verifier, NOW).expect("valid arr");
    assert_eq!(c2.aud, vec!["other", "pgarbor"]);
    assert_eq!(cfg.resolve_role(&c2).expect("role"), "u-2");
}

#[test]
fn rejects_alg_none_and_unsupported_algorithms() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
    for alg in ["none", "NONE", "None", "RS256", "HS384"] {
        let tok = sign_hs256(&format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#), &payload, UNIT_SECRET);
        assert_eq!(cfg.verify_token(&tok, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "alg={alg}");
    }
}

#[test]
fn rejects_malformed_base64_and_structure() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    for bad in ["", "only.two", "a.b.c.d", "..", "!!!.!!!.!!!", "eyJhbGciOiJIUzI1NiJ9=.e30=.abc="] {
        assert_eq!(cfg.verify_token(bad, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "tok={bad}");
    }
    let dup = format!(r#"{{"iss":"https://evil","iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
    assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &dup, UNIT_SECRET), &verifier, NOW).is_err());
}

#[test]
fn rejects_tampered_payload_signature_and_wrong_secret() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice","exp":{}}}"#, NOW + 300);
    let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, UNIT_SECRET);
    let parts: Vec<&str> = tok.split('.').collect();

    let forged_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"postgres","exp":{}}}"#, NOW + 300);
    let forged = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(forged_p.as_bytes()), parts[2]);
    assert!(cfg.verify_token(&forged, &verifier, NOW).is_err());

    let mut sig = URL_SAFE_NO_PAD.decode(parts[2]).expect("sig");
    sig[0] ^= 0x01;
    assert!(cfg.verify_token(&format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(&sig)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&tok, &Hs256Verifier::new(b"wrong-secret-key").expect("v"), NOW).is_err());
    assert!(Hs256Verifier::new(Vec::<u8>::new()).is_err());
}

#[test]
fn rejects_missing_or_wrong_iss_and_aud() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    for payload in [
        format!(r#"{{"aud":"pgarbor","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://other.example","aud":"pgarbor","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","aud":"other","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","aud":[],"exp":{}}}"#, NOW + 300),
    ] {
        let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, UNIT_SECRET);
        assert!(cfg.verify_token(&tok, &verifier, NOW).is_err(), "payload={payload}");
    }
}

#[test]
fn enforces_exp_nbf_future_iat_and_leeway_cap() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config().with_leeway_secs(30);
    let mk = |p: String| sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET);
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 30)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 29)), &verifier, NOW).is_ok());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());

    let capped = base_config().with_leeway_secs(99_999);
    assert_eq!(capped.leeway_secs, MAX_LEEWAY_SECS);
    assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS - 1)), &verifier, NOW).is_err());
    assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS + 1)), &verifier, NOW).is_ok());
}

#[test]
fn default_requires_email_verified_and_rejects_control_escapes() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    assert!(cfg.require_email_verified);
    let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","email":"bob@example.com","exp":{}}}"#, NOW + 60);
    let claims = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET), &verifier, NOW).expect("tok");
    assert!(cfg.resolve_role(&claims).is_err());
    for esc in [r"\u0000", r"\u0001", r"\u001f"] {
        let bad = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"a{esc}b","exp":{}}}"#, NOW + 60);
        assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &bad, UNIT_SECRET), &verifier, NOW).is_err(), "esc={esc}");
    }
}

#[test]
fn role_mapping_precedence_email_verified_and_allowlist() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config()
        .with_require_email_verified(true)
        .with_allowed_roles(["alice", "bob@example.com", "sub-99"]);
    let check = |body: &str| {
        let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor",{body},"exp":{}}}"#, NOW + 60);
        let c = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET), &verifier, NOW).expect("tok");
        cfg.resolve_role(&c)
    };
    assert_eq!(check(r#""preferred_username":"alice","email":"bob@example.com","email_verified":true,"sub":"sub-99""#).expect("r1"), "alice");
    assert_eq!(check(r#""preferred_username":"  ","email":"bob@example.com","email_verified":false,"sub":"sub-99""#).expect("r2"), "sub-99");
    assert!(check(r#""preferred_username":"mallory""#).is_err());
    let nul_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice\u0000admin","exp":{}}}"#, NOW + 60);
    assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &nul_p, UNIT_SECRET), &verifier, NOW).is_err());
}

#[test]
fn pluggable_signature_verifier_supports_custom_kms_hook() {
    struct MockRs256Verifier;
    impl SignatureVerifier for MockRs256Verifier {
        fn supports_alg(&self, alg: &str) -> bool { alg == "RS256" }
        fn verify(&self, alg: &str, kid: Option<&str>, _input: &[u8], sig: &[u8]) -> Result<()> {
            if alg == "RS256" && kid == Some("kms-key-1") && sig == b"kms-ok" {
                Ok(())
            } else {
                Err(auth_error("mock kms rejected"))
            }
        }
    }
    let cfg = base_config().with_require_typ_jwt(true);
    let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT","kid":"kms-key-1"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"svc","exp":{}}}"#, NOW + 60).as_bytes(),
    );
    let claims = cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).expect("ok");
    assert_eq!(cfg.resolve_role(&claims).expect("role"), "svc");
    assert!(cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-no")), &MockRs256Verifier, NOW).is_err());
    let no_typ = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","kid":"kms-key-1"}"#);
    assert!(cfg.verify_token(&format!("{no_typ}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).is_err());
}

fn wrap_der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 5);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(content);
    out
}

fn build_rsa_spki_pem(raw_modulus: &[u8], raw_exponent: &[u8]) -> String {
    let mut rsa_body = wrap_der_tlv(0x02, raw_modulus);
    rsa_body.extend_from_slice(&wrap_der_tlv(0x02, raw_exponent));
    let rsa_seq = wrap_der_tlv(0x30, &rsa_body);
    let mut bitstring_body = vec![0x00];
    bitstring_body.extend_from_slice(&rsa_seq);
    // AlgorithmIdentifier: OID 1.2.840.113549.1.1.1 + NULL
    let alg_id: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let mut spki_body = alg_id.to_vec();
    spki_body.extend_from_slice(&wrap_der_tlv(0x03, &bitstring_body));
    let spki = wrap_der_tlv(0x30, &spki_body);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&spki);
    format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
}

#[test]
fn jwks_rejects_duplicate_keyless_signing_keys() {
    // Two signing keys with no `kid` must be rejected.
    let dup_none = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","use":"sig","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_none.as_bytes(), None).is_err());

    // Explicit `kid: null` duplicates must also be rejected.
    let dup_null = format!(
        r#"{{"keys":[{{"kty":"RSA","kid":null,"n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","kid":null,"n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_null.as_bytes(), None).is_err());

    // A single keyless signing key (alone or alongside a keyed one) remains valid.
    let single_none = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(single_none.as_bytes(), None).is_ok());
    let one_none_one_keyed = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","use":"sig","kid":"rsa-b","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(one_none_one_keyed.as_bytes(), None).is_ok());
}

#[test]
fn jwks_rejects_private_key_field_d() {
    let (_kp, _pem, _cert, ec_x, ec_y) = gen_p256_pair();
    let rsa_priv = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"priv-rsa","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","d":"AQAB"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(rsa_priv.as_bytes(), None).is_err());

    let ec_priv = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"priv-ec","x":"{ec_x}","y":"{ec_y}","d":"AQAB"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(ec_priv.as_bytes(), None).is_err());

    // Even non-signing JWKs must not carry private key field `d`.
    let enc_priv = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"enc","kid":"priv-enc","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","d":"AQAB"}},{{"kty":"RSA","use":"sig","kid":"ok-rsa","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(enc_priv.as_bytes(), None).is_err());
}

#[test]
fn spki_rejects_negative_and_non_minimal_der_rsa_integers() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let valid_e = [0x01u8, 0x00, 0x01];

    // Baseline: minimal positive modulus (single 0x00 sign byte because MSB is set) succeeds.
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &valid_e).as_bytes(), None).is_ok());

    // Negative modulus (MSB set without leading 0x00) rejected.
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&valid_n, &valid_e).as_bytes(), None).is_err());

    // Non-minimal modulus (double leading 0x00) rejected.
    let mut non_minimal_n = vec![0x00, 0x00];
    non_minimal_n.extend_from_slice(&valid_n);
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&non_minimal_n, &valid_e).as_bytes(), None).is_err());

    // Negative exponent (MSB set without leading 0x00) rejected.
    let neg_e = [0x81u8];
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &neg_e).as_bytes(), None).is_err());

    // Non-minimal exponent (leading 0x00 before byte with MSB clear) rejected.
    let non_minimal_e = [0x00u8, 0x01, 0x00, 0x01];
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &non_minimal_e).as_bytes(), None).is_err());
}

#[test]
fn jwks_accepts_documents_up_to_one_mib() {
    let prefix = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"rsa-big","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]"#
    );
    let exact_len = 1024 * 1024;
    let exact_padding = " ".repeat(exact_len - prefix.len() - 1);
    let exact_jwks = format!("{prefix}{exact_padding}}}");
    assert_eq!(exact_jwks.len(), exact_len);
    assert!(AsymmetricVerifier::from_jwks_json(exact_jwks.as_bytes(), None).is_ok());

    let one_over = format!("{prefix}{} }}", " ".repeat(exact_len - prefix.len() - 1));
    assert_eq!(one_over.len(), exact_len + 1);
    assert!(AsymmetricVerifier::from_jwks_json(one_over.as_bytes(), None).is_err());

    let too_large = " ".repeat(exact_len + 1);
    assert!(AsymmetricVerifier::from_jwks_json(too_large.as_bytes(), None).is_err());
}

#[test]
fn jwks_high_key_count_indexed_lookup_and_empty_kid() {
    let mut entries = Vec::with_capacity(256);
    for i in 0..255 {
        entries.push(format!(
            r#"{{"kty":"RSA","use":"sig","alg":"RS256","kid":"k-{i}","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}"#
        ));
    }
    entries.push(format!(
        r#"{{"kty":"RSA","use":"sig","alg":"RS256","kid":"k-target","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}"#
    ));
    let jwks = format!(r#"{{"keys":[{}]}}"#, entries.join(","));
    let verifier = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("high-key-count jwks");
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let tok_target = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":"k-target"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_target, &verifier, now).expect("target").sub.as_deref(), Some("alice"));

    let tok_first = sign_rs256(TEST_RSA_B_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":"k-0"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_first, &verifier, now).expect("first").sub.as_deref(), Some("alice"));

    let tok_empty = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":""}"#, &payload);
    assert!(cfg.verify_token(&tok_empty, &verifier, now).is_err(), "empty kid must not match");
    let tok_missing = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256"}"#, &payload);
    assert!(cfg.verify_token(&tok_missing, &verifier, now).is_err(), "missing kid must not match");

    // Empty kid rejected at JWKS load time (as JWK field and as expected_kid).
    let empty_kid_jwks = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(empty_kid_jwks.as_bytes(), None).is_err());
    assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some(String::new())).is_err());
}

#[test]
fn from_pem_and_jwks_reject_invalid_expected_kid_before_parsing() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);
    let rsa_pem = build_rsa_spki_pem(&minimal_n, &[1, 0, 1]);
    let jwks = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );

    assert!(AsymmetricVerifier::from_pem(rsa_pem.as_bytes(), None).is_ok());
    assert!(AsymmetricVerifier::from_pem(rsa_pem.as_bytes(), Some("k1".into())).is_ok());
    assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some("k1".into())).is_ok());

    let bad_kids = [
        "",
        " ",
        "   \t\n  ",
        "\t",
        "\n",
        " k1",
        "k1 ",
        "\tk1",
        "k1\n",
        "\u{00A0}k1",
        "k1\u{00A0}",
        "k\n1",
        "k\r1",
        "k\x001",
        "k\t1",
        "k\u{0001}1",
        "k\u{007f}1",
        "k\u{0085}1",
        "k\u{00AD}1", "k\u{034F}1", "k\u{061C}1", "k\u{180E}1",
        "k\u{200B}1", "k\u{200C}1", "k\u{200D}1", "k\u{200E}1", "k\u{200F}1",
        "k\u{2028}1", "k\u{2029}1", "k\u{202A}1", "k\u{202B}1", "k\u{202C}1", "k\u{202D}1", "k\u{202E}1",
        "k\u{2060}1", "k\u{2066}1", "k\u{2067}1", "k\u{2068}1", "k\u{2069}1", "k\u{FEFF}1",
        "k\u{00A0}1", "k\u{115F}1", "k\u{2061}1", "k\u{206A}1", "k\u{3164}1", "k\u{FE00}1", "k\u{FFF9}1",
    ];
    for bad in bad_kids {
        // Must reject before PEM parsing (even on malformed/empty input).
        for input in [rsa_pem.as_bytes(), b"not valid pem".as_slice(), b"".as_slice()] {
            let err = AsymmetricVerifier::from_pem(input, Some(bad.into()))
                .expect_err("invalid expected_kid must be rejected in from_pem");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad={bad:?}");
            assert!(
                err.message.contains("OIDC expected kid"),
                "expected kid validation must run before PEM parsing for bad={bad:?}, got: {}",
                err.message
            );
        }
        // Must reject before JWKS parsing (even on malformed/empty input).
        for input in [jwks.as_bytes(), b"not valid json".as_slice(), b"".as_slice()] {
            let err = AsymmetricVerifier::from_jwks_json(input, Some(bad.into()))
                .expect_err("invalid expected_kid must be rejected in from_jwks_json");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad={bad:?}");
            assert!(
                err.message.contains("OIDC expected kid"),
                "expected kid validation must run before JWKS parsing for bad={bad:?}, got: {}",
                err.message
            );
        }
        // Must reject invalid JWK "kid" field values inside JWKS JSON.
        let escaped_bad: String = bad.chars().flat_map(|c| {
            let code = c as u32;
            if code < 0x20 || code == 0x7f || code > 0x7e {
                format!("\\u{code:04x}").chars().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        }).collect();
        let bad_jwk = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"{escaped_bad}","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
        );
        if bad.chars().all(|c| (c as u32) >= 0x20) {
            let err = AsymmetricVerifier::from_jwks_json(bad_jwk.as_bytes(), None)
                .expect_err("invalid JWK kid must be rejected in from_jwks_json");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "jwk bad={bad:?}");
            assert!(
                err.message.contains("OIDC JWK 'kid'"),
                "unexpected JWK kid error for bad={bad:?}: {}",
                err.message
            );
        }
        // Must reject invalid HS256 kid via try_with_kid, OidcAuth::new, and verify.
        let err = Hs256Verifier::new(SECRET).expect("hs256").try_with_kid(bad)
            .expect_err("invalid kid must be rejected in try_with_kid");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "try_with_kid bad={bad:?}");
        assert!(err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", err.message);

        let hs = Hs256Verifier::new(SECRET).expect("hs256").with_kid(bad);
        let auth_err = OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(hs.clone()))
            .expect_err("invalid kid must be rejected in OidcAuth::new");
        assert_eq!(auth_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "OidcAuth::new bad={bad:?}");
        assert!(auth_err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", auth_err.message);

        let verify_err = hs.verify("HS256", Some(bad), b"a.b", b"sig")
            .expect_err("invalid kid must be rejected in Hs256Verifier::verify");
        assert_eq!(verify_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "verify bad={bad:?}");
        assert!(verify_err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", verify_err.message);
    }

    // Valid HS256 kid continues to work with both with_kid and try_with_kid.
    let valid_hs = Hs256Verifier::new(SECRET).expect("hs256").try_with_kid("k1").expect("valid kid");
    assert!(OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(valid_hs)).is_ok());
    let valid_compat = Hs256Verifier::new(SECRET).expect("hs256").with_kid("k1");
    assert!(OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(valid_compat)).is_ok());
}

#[test]
fn jwks_rejects_rsa_private_crt_parameters_even_null_or_non_signing() {
    for param in ["p", "q", "dp", "dq", "qi", "oth"] {
        let val = if param == "oth" { "[]" } else { r#""AQAB""# };
        // Present with value on signing JWK.
        let sig_val = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":{val}}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(sig_val.as_bytes(), None).is_err(), "signing {param}={val}");

        // Present as null on signing JWK.
        let sig_null = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":null}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(sig_null.as_bytes(), None).is_err(), "signing {param}=null");

        // Present (even null) on non-signing JWK alongside a valid signing JWK.
        let enc_null = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"enc","kid":"enc1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":null}},{{"kty":"RSA","use":"sig","kid":"ok","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(enc_null.as_bytes(), None).is_err(), "non-signing {param}=null");
    }
}

#[test]
fn ec_p256_validates_coordinates_and_curve_equation_at_load_time() {
    // Standard NIST P-256 generator G must be accepted.
    let gx = URL_SAFE_NO_PAD.encode([
        0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47,
        0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4, 0x40, 0xF2,
        0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0,
        0xF4, 0xA1, 0x39, 0x45, 0xD8, 0x98, 0xC2, 0x96,
    ]);
    let gy = URL_SAFE_NO_PAD.encode([
        0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B,
        0x8E, 0xE7, 0xEB, 0x4A, 0x7C, 0x0F, 0x9E, 0x16,
        0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE,
        0xCB, 0xB6, 0x40, 0x68, 0x37, 0xBF, 0x51, 0xF5,
    ]);
    let g_jwks = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"g","x":"{gx}","y":"{gy}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(g_jwks.as_bytes(), None).is_ok());

    // Real generated P-256 point perturbed off-curve (y ^ 1) must be rejected.
    let (_kp, _pem, _cert, x_a, y_a) = gen_p256_pair();
    let mut bad_y = URL_SAFE_NO_PAD.decode(&y_a).expect("decode y");
    bad_y[31] ^= 0x01;
    let bad_y_b64 = URL_SAFE_NO_PAD.encode(&bad_y);
    let off_curve = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"off","x":"{x_a}","y":"{bad_y_b64}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(off_curve.as_bytes(), None).is_err());

    // Origin (0, 0) is not on curve.
    let zero_32 = URL_SAFE_NO_PAD.encode([0u8; 32]);
    let origin = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"zero","x":"{zero_32}","y":"{zero_32}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(origin.as_bytes(), None).is_err());

    // Out-of-range coordinate x == p or y == p must be rejected.
    let p_bytes: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    let p_b64 = URL_SAFE_NO_PAD.encode(p_bytes);
    for (x, y) in [(&p_b64, &y_a), (&x_a, &p_b64)] {
        let oor = format!(
            r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"oor","x":"{x}","y":"{y}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(oor.as_bytes(), None).is_err());
    }
}

#[test]
fn rsa_exponent_validation_rejects_invalid_and_oversized_exponents() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);

    // Valid small odd exponents accepted: 3, 65537, and 64-bit odd exponent.
    for ok_e in [vec![3u8], vec![1, 0, 1], vec![0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]] {
        let e_b64 = URL_SAFE_NO_PAD.encode(&ok_e);
        let jwks = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"ok","n":"{TEST_RSA_A_N}","e":"{e_b64}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).is_ok(), "e={ok_e:?}");
        assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &ok_e).as_bytes(), None).is_ok(), "pem e={ok_e:?}");
    }

    // Rejected: 0, 1, 2, 4, 65536 (even), and 65-bit odd (9 bytes).
    for bad_e in [
        vec![0u8],
        vec![1u8],
        vec![2u8],
        vec![4u8],
        vec![1, 0, 0],
        vec![1, 0, 0, 0, 0, 0, 0, 0, 1],
    ] {
        let e_b64 = URL_SAFE_NO_PAD.encode(&bad_e);
        let jwks = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"bad","n":"{TEST_RSA_A_N}","e":"{e_b64}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).is_err(), "jwks e={bad_e:?}");
        assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &bad_e).as_bytes(), None).is_err(), "pem e={bad_e:?}");
    }
}

#[test]
fn validate_kid_str_enforces_max_length_and_invisible_chars() {
    assert!(validate_kid_str(&"k".repeat(256), "kid").is_ok());
    let err = validate_kid_str(&"k".repeat(257), "OIDC expected kid").expect_err("257B kid");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert!(err.message.contains("256"), "unexpected error: {}", err.message);
    let mb = "é".repeat(129); // 129 chars, 258 UTF-8 bytes
    assert_eq!(validate_kid_str(&mb, "kid").expect_err("mb >256B").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    for ch in [
        '\u{00A0}', '\u{034F}', '\u{115F}', '\u{180E}', '\u{2060}',
        '\u{2061}', '\u{206A}', '\u{3164}', '\u{FE00}', '\u{FFF9}',
    ] {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char {ch:?}");
        assert_eq!(validate_kid_str(&format!("k{ch}1"), "kid").expect_err("invis").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }
}

#[test]
fn validate_kid_str_rejects_expanded_unicode_spaces_and_variation_selectors() {
    let mut forbidden = vec![
        '\u{1680}', // Ogham space mark
        '\u{202F}', // narrow no-break space
        '\u{205F}', // medium mathematical space
        '\u{2800}', // braille pattern blank
        '\u{3000}', // ideographic space
        '\u{E0100}', // variation selector supplement start
        '\u{E0177}', // variation selector supplement interior
        '\u{E01EF}', // variation selector supplement end
    ];
    forbidden.extend('\u{2000}'..='\u{200A}');
    for ch in forbidden {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char U+{:04X}", ch as u32);
        for candidate in [format!("k{ch}1"), format!("{ch}k"), format!("k{ch}")] {
            let err = validate_kid_str(&candidate, "kid")
                .expect_err("expanded forbidden kid char must be rejected");
            assert_eq!(
                err.sqlstate,
                SqlState::INVALID_PARAMETER_VALUE,
                "char U+{:04X} in {candidate:?}",
                ch as u32
            );
        }
    }

    for valid in ["k1", "rsa-2026.01", "idp_key/1:v2", "é-kid", "日本語", "k\u{2010}1"] {
        assert!(valid.chars().all(|c| !is_forbidden_kid_char(c)), "unexpected forbidden char in {valid:?}");
        assert!(validate_kid_str(valid, "kid").is_ok(), "expected valid kid {valid:?}");
    }
}

#[test]
fn validate_kid_str_rejects_bp2_4_invisible_and_tag_chars() {
    for ch in [
        '\u{2065}',
        '\u{17B4}',
        '\u{17B5}',
        '\u{180B}',
        '\u{180D}',
        '\u{180F}',
        '\u{FFA0}',
        '\u{E0000}',
        '\u{E0020}',
        '\u{E007F}',
    ] {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char U+{:04X}", ch as u32);
        for candidate in [format!("{ch}k"), format!("k{ch}1"), format!("k{ch}")] {
            let err = validate_kid_str(&candidate, "kid")
                .expect_err("B-P2-4 forbidden kid char must be rejected");
            assert_eq!(
                err.sqlstate,
                SqlState::INVALID_PARAMETER_VALUE,
                "char U+{:04X} in {candidate:?}",
                ch as u32
            );
            assert_eq!(err.sqlstate.code(), "22023");
        }
    }

    for valid in ["k1", "rsa-2026.01", "idp_key/1:v2", "é-kid", "日本語"] {
        assert!(valid.chars().all(|c| !is_forbidden_kid_char(c)), "unexpected forbidden char in {valid:?}");
        assert!(validate_kid_str(valid, "kid").is_ok(), "expected valid kid {valid:?}");
    }
}
