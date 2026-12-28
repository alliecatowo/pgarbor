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

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use pgarbor::Database;
use pgarbor_wire::consts::{
    AUTH_OK, AUTH_SASL, AUTH_SASL_CONTINUE, AUTH_SASL_FINAL, GSSENC_REQUEST_CODE, PROTOCOL_3_0,
    SASL_SCRAM_SHA_256, SASL_SCRAM_SHA_256_PLUS, SSL_REQUEST_CODE,
};
use pgarbor_wire::hba::Rules;
use pgarbor_wire::tls::ClientCert;
use pgarbor_wire::{AuthPolicy, Server, ServerConfig};
use rcgen::{
    date_time_ymd, BasicConstraints, Certificate, CertificateParams,
    CertificateRevocationListParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyIdMethod, KeyPair, KeyUsagePurpose, RevocationReason, RevokedCertParams, SanType,
    SerialNumber, SignatureAlgorithm, PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
    PKCS_ED25519,
};
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::version::{TLS12, TLS13};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, SupportedProtocolVersion};
use sha2::{Digest, Sha256, Sha384, Sha512};

const TEST_PASSWORD: &str = "Enterprise-Tls-Test-Pw-42!";
const ALPN_POSTGRESQL: &[u8] = b"postgresql";

type HmacSha256 = Hmac<Sha256>;
type TlsStream = StreamOwned<ClientConnection, TcpStream>;

struct GeneratedCa {
    cert: Certificate,
    key: KeyPair,
    pem: String,
    serial: u64,
}

struct GeneratedCert {
    pem: String,
    key_pem: String,
    der: Vec<u8>,
    serial_dec: String,
}

fn write_pem(dir: &Path, name: &str, content: &str, secret: bool) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).expect("write pem");
    if secret {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
    }
    path
}

fn cert_serial_dec(der: &[u8]) -> String {
    let ([], parsed) = x509_parser::parse_x509_certificate(der).expect("parse x509 cert") else {
        panic!("trailing bytes in certificate DER");
    };
    parsed.serial.to_string()
}

fn generate_ca(cn: &str, alg: &'static SignatureAlgorithm, serial: u64) -> GeneratedCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(SerialNumber::from(serial));
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("ca key");
    let cert = params.self_signed(&key).expect("ca cert");
    let pem = cert.pem();
    GeneratedCa { cert, key, pem, serial }
}

fn generate_intermediate_ca(parent: &GeneratedCa, cn: &str, serial: u64) -> GeneratedCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("inter params");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(SerialNumber::from(serial));
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("inter key");
    let cert = params
        .signed_by(&key, &parent.cert, &parent.key)
        .expect("inter cert");
    let pem = cert.pem();
    GeneratedCa { cert, key, pem, serial }
}

fn issue_server_cert(
    ca: &GeneratedCa,
    cn: &str,
    alg: &'static SignatureAlgorithm,
    serial: u64,
) -> GeneratedCert {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("ip")));
    params.serial_number = Some(SerialNumber::from(serial));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("srv key");
    let cert = params.signed_by(&key, &ca.cert, &ca.key).expect("srv cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

fn generate_self_signed_server_cert(alg: &'static SignatureAlgorithm) -> GeneratedCert {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("ip")));
    params.is_ca = IsCa::NoCa;
    params.serial_number = Some(SerialNumber::from(100u64));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "localhost");
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("srv key");
    let cert = params.self_signed(&key).expect("srv cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

fn issue_client_cert(
    ca: &GeneratedCa,
    cn: Option<&str>,
    org: Option<&str>,
    serial: u64,
    eku: ExtendedKeyUsagePurpose,
) -> GeneratedCert {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("cli params");
    params.is_ca = IsCa::NoCa;
    params.serial_number = Some(SerialNumber::from(serial));
    params.extended_key_usages = vec![eku];
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    if let Some(c) = cn {
        dn.push(DnType::CommonName, c);
    }
    if let Some(o) = org {
        dn.push(DnType::OrganizationName, o);
    }
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("cli key");
    let cert = params.signed_by(&key, &ca.cert, &ca.key).expect("cli cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

fn make_crl_pem(
    issuer: &GeneratedCa,
    revoked_serials: &[u64],
    this_offset: (bool, Duration),
    next_offset: (bool, Duration),
) -> String {
    let now = date_time_ymd(1970, 1, 1)
        + SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch");
    let this_update = if this_offset.0 {
        now + this_offset.1
    } else {
        now - this_offset.1
    };
    let next_update = if next_offset.0 {
        now + next_offset.1
    } else {
        now - next_offset.1
    };
    let revoked_certs = revoked_serials
        .iter()
        .map(|&serial| RevokedCertParams {
            serial_number: SerialNumber::from(serial),
            revocation_time: this_update,
            reason_code: Some(RevocationReason::KeyCompromise),
            invalidity_date: None,
        })
        .collect();
    CertificateRevocationListParams {
        this_update,
        next_update,
        crl_number: SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs,
        key_identifier_method: KeyIdMethod::Sha256,
    }
    .signed_by(&issuer.cert, &issuer.key)
    .expect("sign crl")
    .pem()
    .expect("crl pem")
}

fn make_current_crl_pem(issuer: &GeneratedCa, revoked_serials: &[u64]) -> String {
    make_crl_pem(
        issuer,
        revoked_serials,
        (false, Duration::from_secs(3600)),
        (true, Duration::from_secs(86_400)),
    )
}

fn make_expired_crl_pem(issuer: &GeneratedCa) -> String {
    CertificateRevocationListParams {
        this_update: date_time_ymd(2000, 1, 1),
        next_update: date_time_ymd(2000, 1, 2),
        crl_number: SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs: Vec::new(),
        key_identifier_method: KeyIdMethod::Sha256,
    }
    .signed_by(&issuer.cert, &issuer.key)
    .expect("expired crl")
    .pem()
    .expect("expired crl pem")
}

fn generate_openssl_rsa_cert(dir: &Path, name: &str, digest_flag: &str) -> (PathBuf, PathBuf, String, Vec<u8>) {
    let cert_path = dir.join(format!("{name}.crt"));
    let key_path = dir.join(format!("{name}.key"));
    let cnf_path = dir.join(format!("{name}.cnf"));
    std::fs::write(
        &cnf_path,
        "[req]\n\
         distinguished_name = dn\n\
         x509_extensions = v3_ext\n\
         prompt = no\n\
         \n\
         [dn]\n\
         CN = localhost\n\
         \n\
         [v3_ext]\n\
         basicConstraints = critical,CA:FALSE\n\
         subjectAltName = DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write minimal openssl config");
    let output = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            digest_flag,
            "-nodes",
            "-days",
            "1",
            "-set_serial",
            "1",
            "-config",
        ])
        .arg(&cnf_path)
        .arg("-out")
        .arg(&cert_path)
        .arg("-keyout")
        .arg(&key_path)
        .output()
        .expect("run openssl to generate ephemeral RSA test cert");
    assert!(
        output.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod rsa key");
    }
    let cert_pem = std::fs::read_to_string(&cert_path).expect("read rsa cert pem");
    let der = load_certs(&cert_pem)
        .into_iter()
        .next()
        .expect("rsa leaf der")
        .to_vec();
    (cert_path, key_path, cert_pem, der)
}

fn load_certs(pem: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse cert pem")
}

fn load_key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).expect("parse key pem")
}

fn make_client_config(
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

fn open_tcp(addr: SocketAddr) -> TcpStream {
    let tcp = TcpStream::connect(addr).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    tcp
}

fn send_ssl_request(tcp: &mut TcpStream) -> u8 {
    tcp.write_all(&8u32.to_be_bytes()).expect("ssl req len");
    tcp.write_all(&SSL_REQUEST_CODE.to_be_bytes())
        .expect("SSLRequest");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("ssl answer");
    ans[0]
}

fn send_gssenc_request(tcp: &mut TcpStream) -> u8 {
    tcp.write_all(&8u32.to_be_bytes()).expect("gss req len");
    tcp.write_all(&GSSENC_REQUEST_CODE.to_be_bytes())
        .expect("GSSENCRequest");
    let mut ans = [0u8; 1];
    tcp.read_exact(&mut ans).expect("gss answer");
    ans[0]
}

fn complete_tls_client(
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

fn connect_tls_upgrade(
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

fn connect_tls_direct(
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
fn tls_upgrade_rejected(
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

fn tls_direct_rejected(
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

fn startup_packet(user: &str, db: &str) -> Vec<u8> {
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

fn send_frame(out: &mut impl Write, tag: u8, body: &[u8]) {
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

fn read_until_ready(s: &mut impl Read) -> Vec<(u8, Vec<u8>)> {
    let mut frames = Vec::new();
    loop {
        let (tag, body) = read_frame(s);
        frames.push((tag, body));
        if tag == b'Z' {
            return frames;
        }
    }
}

fn read_until_ready_or_error(s: &mut impl Read) -> Result<Vec<(u8, Vec<u8>)>, (Option<String>, Option<String>)> {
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

fn send_query(s: &mut impl Write, sql: &str) {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    send_frame(s, b'Q', &body);
    s.flush().expect("flush query");
}

fn encode_parse(buf: &mut Vec<u8>, stmt: &str, sql: &str, param_oids: &[u32]) {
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

fn encode_bind(buf: &mut Vec<u8>, portal: &str, stmt: &str, params: &[Option<&[u8]>]) {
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

fn encode_execute(buf: &mut Vec<u8>, portal: &str, max_rows: i32) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(&max_rows.to_be_bytes());
    push_frame(buf, b'E', &body);
}

fn encode_sync(buf: &mut Vec<u8>) {
    push_frame(buf, b'S', &[]);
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

fn query_rows(s: &mut (impl Read + Write), sql: &str) -> Vec<Vec<Option<String>>> {
    send_query(s, sql);
    decode_rows(&read_until_ready_or_error(s).expect("query ok"))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn expected_endpoint_digest(leaf_der: &[u8]) -> Option<Vec<u8>> {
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

fn scram_authenticate(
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

fn setup_db(roles: &[&str], with_preview_branch: bool) -> Database {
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

    let cases: [(&str, &Path, &Path, &str, &[u8], usize); 5] = [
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
