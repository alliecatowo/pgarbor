// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Native Rust enterprise TLS integration suite:
//! - TLSv1.2 and TLSv1.3 over SSLRequest upgrade and direct ALPN `postgresql`
//! - SCRAM-SHA-256-PLUS channel binding (`tls-server-end-point`) across
//!   SHA-256, SHA-384, SHA-512, and ECDSA server certificates (plus Ed25519
//!   no-PLUS fallback and mismatch/downgrade rejection)
//! - HBA first-match rule precedence, `hostssl`/`hostnossl`, branch policy,
//!   and live `reload_hba` updates
//! - Client certificate authentication (`cert`, `verify-ca`, `verify-full`),
//!   intermediate chains, and CRL revocation/validation enforcement
//! - Large frames and multi-statement extended-protocol pipelining over TLS

#[path = "tls_enterprise_certs.rs"]
mod certs;
#[path = "tls_enterprise_versions.rs"]
mod versions;
#[path = "tls_enterprise_hba_mtls.rs"]
mod hba_mtls;
#[path = "tls_enterprise_crl_pipe.rs"]
mod crl_pipe;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use pgarbor::Database;
use pgarbor_wire::consts::{
    AUTH_OK, AUTH_SASL, AUTH_SASL_CONTINUE, AUTH_SASL_FINAL, GSSENC_REQUEST_CODE, PROTOCOL_3_0,
    SSL_REQUEST_CODE,
};
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, SupportedProtocolVersion};
use sha2::{Digest, Sha256, Sha384, Sha512};

use certs::{load_certs, load_key};

pub(super) const TEST_PASSWORD: &str = "Enterprise-Tls-Test-Pw-42!";
pub(super) const ALPN_POSTGRESQL: &[u8] = b"postgresql";

type HmacSha256 = Hmac<Sha256>;
pub(super) type TlsStream = StreamOwned<ClientConnection, TcpStream>;

pub(super) fn make_client_config(
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
    versions: &[&'static SupportedProtocolVersion],
    alpn: Option<&[u8]>,
) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for cert in load_certs(ca_pem) {
        roots.add(cert).expect("add root cert");
    }
    let builder = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(versions)
        .expect("protocol versions")
        .with_root_certificates(roots);
    let mut cfg = match client_pair {
        Some((cert_pem, key_pem)) => builder
            .with_client_auth_cert(load_certs(cert_pem), load_key(key_pem))
            .expect("client cert"),
        None => builder.with_no_client_auth(),
    };
    if let Some(proto) = alpn {
        cfg.alpn_protocols = vec![proto.to_vec()];
    }
    Arc::new(cfg)
}

pub(super) fn open_tcp(addr: SocketAddr) -> TcpStream {
    let tcp = TcpStream::connect(addr).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    tcp
}

pub(super) fn send_ssl_request(tcp: &mut TcpStream) -> u8 {
    tcp.write_all(&8u32.to_be_bytes()).expect("ssl req len");
    tcp.write_all(&SSL_REQUEST_CODE.to_be_bytes())
        .expect("SSLRequest");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("ssl answer");
    ans[0]
}

pub(super) fn send_gssenc_request(tcp: &mut TcpStream) -> u8 {
    tcp.write_all(&8u32.to_be_bytes()).expect("gss req len");
    tcp.write_all(&GSSENC_REQUEST_CODE.to_be_bytes())
        .expect("GSSENCRequest");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("gss answer");
    ans[0]
}

pub(super) fn complete_tls_client(
    mut tcp: TcpStream,
    server_name: &str,
    cfg: Arc<ClientConfig>,
) -> io::Result<TlsStream> {
    let name = ServerName::try_from(server_name.to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut conn = ClientConnection::new(cfg, name).map_err(io::Error::other)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    Ok(StreamOwned::new(conn, tcp))
}

pub(super) fn connect_tls_upgrade(
    addr: SocketAddr,
    server_name: &str,
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
    versions: &[&'static SupportedProtocolVersion],
) -> TlsStream {
    let mut tcp = open_tcp(addr);
    assert_eq!(send_ssl_request(&mut tcp), b'S');
    let cfg = make_client_config(ca_pem, client_pair, versions, None);
    complete_tls_client(tcp, server_name, cfg).expect("upgrade tls handshake")
}

pub(super) fn connect_tls_direct(
    addr: SocketAddr,
    server_name: &str,
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
    versions: &[&'static SupportedProtocolVersion],
    alpn: Option<&[u8]>,
) -> TlsStream {
    let tcp = open_tcp(addr);
    let cfg = make_client_config(ca_pem, client_pair, versions, alpn);
    complete_tls_client(tcp, server_name, cfg).expect("direct tls handshake")
}

/// Returns `true` when the server rejected the handshake (either during TLS negotiation
/// or immediately after TLS 1.3 handshake via alert/EOF on the first startup read).
pub(super) fn tls_upgrade_rejected(
    addr: SocketAddr,
    server_name: &str,
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
    versions: &[&'static SupportedProtocolVersion],
) -> bool {
    let mut tcp = open_tcp(addr);
    if send_ssl_request(&mut tcp) != b'S' {
        return true;
    }
    let cfg = make_client_config(ca_pem, client_pair, versions, None);
    handshake_rejected(tcp, server_name, cfg)
}

pub(super) fn tls_direct_rejected(
    addr: SocketAddr,
    server_name: &str,
    ca_pem: &str,
    client_pair: Option<(&str, &str)>,
    versions: &[&'static SupportedProtocolVersion],
    alpn: Option<&[u8]>,
) -> bool {
    let tcp = open_tcp(addr);
    let cfg = make_client_config(ca_pem, client_pair, versions, alpn);
    handshake_rejected(tcp, server_name, cfg)
}

fn handshake_rejected(tcp: TcpStream, server_name: &str, cfg: Arc<ClientConfig>) -> bool {
    let mut stream = match complete_tls_client(tcp, server_name, cfg) {
        Ok(s) => s,
        Err(_) => return true,
    };
    if stream.write_all(&startup_packet("postgres", "postgres")).is_err() {
        return true;
    }
    let _ = stream.flush();
    let mut probe = [0u8; 16];
    matches!(stream.read(&mut probe), Ok(0) | Err(_))
}

pub(super) fn startup_packet(user: &str, db: &str) -> Vec<u8> {
    let mut body = PROTOCOL_3_0.to_be_bytes().to_vec();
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

pub(super) fn send_frame(out: &mut impl Write, tag: u8, body: &[u8]) {
    out.write_all(&[tag]).expect("frame tag");
    out.write_all(&((body.len() + 4) as u32).to_be_bytes())
        .expect("frame len");
    out.write_all(body).expect("frame body");
}

fn push_frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    buf.extend_from_slice(body);
}

fn try_read_frame(s: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    s.read_exact(&mut hdr)?;
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    s.read_exact(&mut body)?;
    Ok((hdr[0], body))
}

fn read_frame(s: &mut impl Read) -> (u8, Vec<u8>) {
    try_read_frame(s).expect("read frame")
}

pub(super) fn read_until_ready(s: &mut impl Read) -> Vec<(u8, Vec<u8>)> {
    let mut frames = Vec::new();
    loop {
        let (tag, body) = read_frame(s);
        frames.push((tag, body));
        if tag == b'Z' {
            return frames;
        }
    }
}

type WireFrame = (u8, Vec<u8>);
type ErrorFields = (Option<String>, Option<String>);

pub(super) fn read_until_ready_or_error(s: &mut impl Read) -> Result<Vec<WireFrame>, ErrorFields> {
    let mut frames = Vec::new();
    loop {
        let (tag, body) = read_frame(s);
        if tag == b'E' {
            return Err(parse_error_fields(&body));
        }
        frames.push((tag, body));
        if tag == b'Z' {
            return Ok(frames);
        }
    }
}

pub(super) fn send_query(s: &mut impl Write, sql: &str) {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    send_frame(s, b'Q', &body);
    s.flush().expect("flush query");
}

pub(super) fn encode_parse(buf: &mut Vec<u8>, stmt: &str, sql: &str, param_oids: &[u32]) {
    let mut body = Vec::new();
    body.extend_from_slice(stmt.as_bytes());
    body.push(0);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    body.extend_from_slice(&(param_oids.len() as i16).to_be_bytes());
    for oid in param_oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    push_frame(buf, b'P', &body);
}

pub(super) fn encode_bind(buf: &mut Vec<u8>, portal: &str, stmt: &str, params: &[Option<&[u8]>]) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(stmt.as_bytes());
    body.push(0);
    // 0 parameter format codes -> all text
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for p in params {
        match p {
            Some(bytes) => {
                body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    // 0 result format codes -> all text
    body.extend_from_slice(&0i16.to_be_bytes());
    push_frame(buf, b'B', &body);
}

pub(super) fn encode_execute(buf: &mut Vec<u8>, portal: &str, max_rows: i32) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(&max_rows.to_be_bytes());
    push_frame(buf, b'E', &body);
}

pub(super) fn encode_sync(buf: &mut Vec<u8>) {
    push_frame(buf, b'S', &[]);
}

pub(super) fn decode_rows(frames: &[(u8, Vec<u8>)]) -> Vec<Vec<Option<String>>> {
    frames
        .iter()
        .filter(|(tag, _)| *tag == b'D')
        .map(|(_, body)| {
            let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
            let mut pos = 2usize;
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                let len = i32::from_be_bytes([
                    body[pos],
                    body[pos + 1],
                    body[pos + 2],
                    body[pos + 3],
                ]);
                pos += 4;
                if len < 0 {
                    row.push(None);
                } else {
                    let n = len as usize;
                    row.push(Some(
                        String::from_utf8(body[pos..pos + n].to_vec()).expect("utf8 col"),
                    ));
                    pos += n;
                }
            }
            row
        })
        .collect()
}

fn parse_error_fields(body: &[u8]) -> (Option<String>, Option<String>) {
    let mut code = None;
    let mut msg = None;
    let mut pos = 0usize;
    while pos < body.len() && body[pos] != 0 {
        let field = body[pos];
        pos += 1;
        let Some(end) = body[pos..].iter().position(|&b| b == 0) else {
            break;
        };
        let val = String::from_utf8_lossy(&body[pos..pos + end]).into_owned();
        pos += end + 1;
        if field == b'C' {
            code = Some(val);
        } else if field == b'M' {
            msg = Some(val);
        }
    }
    (code, msg)
}

pub(super) fn query_rows(s: &mut (impl Read + Write), sql: &str) -> Vec<Vec<Option<String>>> {
    send_query(s, sql);
    decode_rows(&read_until_ready_or_error(s).expect("query ok"))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub(super) fn expected_endpoint_digest(leaf_der: &[u8]) -> Option<Vec<u8>> {
    use x509_parser::oid_registry::{
        OID_PKCS1_SHA256WITHRSA, OID_PKCS1_SHA384WITHRSA, OID_PKCS1_SHA512WITHRSA,
        OID_SIG_ECDSA_WITH_SHA256, OID_SIG_ECDSA_WITH_SHA384, OID_SIG_ECDSA_WITH_SHA512,
    };
    let ([], cert) = x509_parser::parse_x509_certificate(leaf_der).ok()? else {
        return None;
    };
    let oid = &cert.signature_algorithm.algorithm;
    if oid == &OID_PKCS1_SHA256WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA256 {
        Some(Sha256::digest(leaf_der).to_vec())
    } else if oid == &OID_PKCS1_SHA384WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA384 {
        Some(Sha384::digest(leaf_der).to_vec())
    } else if oid == &OID_PKCS1_SHA512WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA512 {
        Some(Sha512::digest(leaf_der).to_vec())
    } else {
        None
    }
}

fn parse_sasl_mechanisms(body: &[u8]) -> Vec<String> {
    let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(code, AUTH_SASL, "expected AuthenticationSASL");
    let mut mechs = Vec::new();
    let mut pos = 4usize;
    while pos < body.len() && body[pos] != 0 {
        let end = body[pos..].iter().position(|&b| b == 0).expect("nul");
        mechs.push(
            String::from_utf8(body[pos..pos + end].to_vec()).expect("utf8 mech"),
        );
        pos += end + 1;
    }
    mechs
}

fn parse_scram_attr(msg: &str, key: char) -> String {
    msg.split(',')
        .find_map(|part| {
            let mut chars = part.chars();
            let k = chars.next()?;
            if k == key && chars.next()? == '=' {
                Some(chars.as_str().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing SCRAM attribute {key} in {msg}"))
}

pub(super) fn scram_authenticate(
    s: &mut (impl Read + Write),
    user: &str,
    db: &str,
    password: &str,
    mechanism: &str,
    gs2_header: &str,
    binding_bytes: &[u8],
) -> Result<Vec<String>, (Option<String>, Option<String>)> {
    s.write_all(&startup_packet(user, db)).expect("startup");
    s.flush().expect("flush startup");
    let (tag, body) = read_frame(s);
    if tag == b'E' {
        return Err(parse_error_fields(&body));
    }
    assert_eq!(tag, b'R', "expected AuthenticationSASL");
    let offered = parse_sasl_mechanisms(&body);

    let mut nonce_raw = [0u8; 18];
    rand::fill(&mut nonce_raw);
    let client_nonce = STANDARD.encode(nonce_raw);
    let client_first_bare = format!("n=,r={client_nonce}");
    let client_first = format!("{gs2_header}{client_first_bare}");

    let mut init = Vec::new();
    init.extend_from_slice(mechanism.as_bytes());
    init.push(0);
    init.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
    init.extend_from_slice(client_first.as_bytes());
    send_frame(s, b'p', &init);
    s.flush().expect("flush SASLInitialResponse");

    let (tag, body) = read_frame(s);
    if tag == b'E' {
        return Err(parse_error_fields(&body));
    }
    assert_eq!(tag, b'R', "expected AuthenticationSASLContinue");
    let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(code, AUTH_SASL_CONTINUE);
    let server_first = std::str::from_utf8(&body[4..]).expect("utf8 server_first");

    let full_nonce = parse_scram_attr(server_first, 'r');
    let salt = STANDARD
        .decode(parse_scram_attr(server_first, 's'))
        .expect("b64 salt");
    let iterations: u32 = parse_scram_attr(server_first, 'i')
        .parse()
        .expect("iterations");

    let mut salted_password = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut salted_password);
    let client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key: [u8; 32] = Sha256::digest(client_key).into();
    let server_key = hmac_sha256(&salted_password, b"Server Key");

    let mut c_payload = gs2_header.as_bytes().to_vec();
    c_payload.extend_from_slice(binding_bytes);
    let without_proof = format!("c={},r={full_nonce}", STANDARD.encode(&c_payload));
    let auth_message = format!("{client_first_bare},{server_first},{without_proof}");
    let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ client_sig[i];
    }
    let client_final = format!("{without_proof},p={}", STANDARD.encode(proof));
    send_frame(s, b'p', client_final.as_bytes());
    s.flush().expect("flush SASLResponse");

    let (tag, body) = read_frame(s);
    if tag == b'E' {
        return Err(parse_error_fields(&body));
    }
    assert_eq!(tag, b'R', "expected AuthenticationSASLFinal");
    let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(code, AUTH_SASL_FINAL);
    let server_final = std::str::from_utf8(&body[4..]).expect("utf8 server_final");
    let expected_v = format!(
        "v={}",
        STANDARD.encode(hmac_sha256(&server_key, auth_message.as_bytes()))
    );
    assert_eq!(server_final, expected_v, "server SCRAM signature mismatch");

    let (tag, body) = read_frame(s);
    assert_eq!(tag, b'R', "expected AuthenticationOk");
    assert_eq!(
        i32::from_be_bytes([body[0], body[1], body[2], body[3]]),
        AUTH_OK
    );
    read_until_ready_or_error(s)?;
    Ok(offered)
}

pub(super) fn setup_db(roles: &[&str], with_preview_branch: bool) -> Database {
    let db = Database::in_memory().expect("in-memory db");
    let mut session = db.session("main", Default::default()).expect("setup session");
    let mut sql = format!(
        "CREATE ROLE disabled NOLOGIN;\n\
         CREATE ROLE observer NOLOGIN;\n\
         GRANT pg_read_all_stats TO observer;\n\
         ALTER ROLE postgres PASSWORD '{TEST_PASSWORD}';\n"
    );
    for role in roles {
        sql.push_str(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD '{TEST_PASSWORD}';\n"
        ));
    }
    session.simple_query(&sql).expect("seed roles");
    session.close();
    if with_preview_branch {
        db.create_branch("preview", "main").expect("create preview branch");
    }
    db
}
