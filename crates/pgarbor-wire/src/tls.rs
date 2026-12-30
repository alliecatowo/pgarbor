// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Mandatory TCP encryption. The registry holds a raw shutdown handle, but the frame
//! reader and writer share one TLS session. Never feed pre-handshake bytes to framing.
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Instant;

use pgarbor_common::{PgError, Result, SqlState};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer, pem::PemObject};

use crate::config::{ServerConfig, TlsPolicy};
use crate::consts::{GSSENC_REQUEST_CODE, SSL_REQUEST_CODE};
use crate::transport::Stream;

/// All configured client certificate policies require a trusted TLS client chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientCert {
    /// Require a trusted chain in addition to password authentication.
    VerifyCa,
    /// Also require the leaf's unique subject CN to equal the database role.
    VerifyFull,
}

#[derive(Clone, Copy)]
enum ClientMode {
    Listener(ClientCert),
    PerRule,
}

#[derive(Clone)]
struct TlsPaths {
    cert: PathBuf,
    key: PathBuf,
    minimum: String,
    client: Option<(ClientMode, PathBuf)>,
    crl: Option<PathBuf>,
}

#[derive(Clone)]
struct TlsSnapshot {
    config: Arc<rustls::ServerConfig>,
    endpoint: Option<Vec<u8>>,
}

/// Live-reloadable TLS configuration wrapper shared by listeners and handshakes.
/// Reloads build and validate the new `rustls::ServerConfig` completely before swapping,
/// preserving the previous valid configuration on any error.
#[derive(Clone)]
pub struct ReloadableTlsConfig {
    active: Arc<RwLock<TlsSnapshot>>,
    reload_mu: Arc<Mutex<()>>,
    paths: TlsPaths,
}

impl ReloadableTlsConfig {
    /// Snapshot the currently active `rustls::ServerConfig` for a new handshake.
    pub fn current_config(&self) -> Arc<rustls::ServerConfig> {
        self.active.read().unwrap_or_else(|e| e.into_inner()).config.clone()
    }

    /// Snapshot both the active `rustls::ServerConfig` and its matching RFC 5929 digest atomically.
    pub(crate) fn current_snapshot(&self) -> (Arc<rustls::ServerConfig>, Option<Vec<u8>>) {
        let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
        (guard.config.clone(), guard.endpoint.clone())
    }

    /// Snapshot the RFC 5929 `tls-server-end-point` digest of the active leaf certificate.
    pub fn current_endpoint(&self) -> Option<Vec<u8>> {
        self.active.read().unwrap_or_else(|e| e.into_inner()).endpoint.clone()
    }

    /// Re-read and validate cert, key, CA, and CRL files before atomically swapping the active
    /// configuration. Any read or validation error leaves the previous valid config intact.
    pub fn reload(&self) -> Result<()> {
        let _reload_guard = self.reload_mu.lock().unwrap_or_else(|e| e.into_inner());
        let client = self.paths.client.as_ref().map(|(policy, ca)| ClientTrust {
            policy: *policy,
            ca: ca.as_path(),
            crl: self.paths.crl.as_deref(),
        });
        let (config, endpoint) =
            build_server_config(&self.paths.cert, &self.paths.key, &self.paths.minimum, client.as_ref())?;
        let mut guard = self.active.write().unwrap_or_else(|e| e.into_inner());
        *guard = TlsSnapshot { config: Arc::new(config), endpoint };
        Ok(())
    }
}

impl std::fmt::Debug for ReloadableTlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReloadableTlsConfig")
    }
}

type EndpointMap = Arc<Mutex<HashMap<usize, (Weak<Mutex<rustls::ServerConnection>>, Option<Vec<u8>>)>>>;

#[derive(Clone)]
pub struct Identity {
    reloadable: ReloadableTlsConfig,
    endpoints: EndpointMap,
    cert: String,
    key: String,
    minimum: String,
    client: Option<(ClientMode, String)>,
    crl: Option<String>,
}

// RFC 5929 §4. Hash the complete DER leaf using its signature digest.
// A single configured chain is shared by every handshake for this identity.
// Never guess a digest for an unsupported certificate signature.
fn server_endpoint(leaf: &CertificateDer<'_>) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
    use x509_parser::{oid_registry::*, signature_algorithm::SignatureAlgorithm};
    let der = leaf.as_ref();
    let ([], cert) = x509_parser::parse_x509_certificate(der).ok()? else { return None };
    let alg = &cert.signature_algorithm;
    let oid = &alg.algorithm;
    if oid == &OID_PKCS1_RSASSAPSS {
        let SignatureAlgorithm::RSASSA_PSS(params) = SignatureAlgorithm::try_from(alg).ok()? else { return None };
        let hash = params.hash_algorithm_oid();
        if hash == &OID_NIST_HASH_SHA384 { return Some(Sha384::digest(der).to_vec()); }
        if hash == &OID_NIST_HASH_SHA512 { return Some(Sha512::digest(der).to_vec()); }
        if hash == &OID_NIST_HASH_SHA256 || hash == &OID_HASH_SHA1 { return Some(Sha256::digest(der).to_vec()); }
        return None;
    }
    if oid == &OID_PKCS1_SHA384WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA384 {
        Some(Sha384::digest(der).to_vec())
    } else if oid == &OID_PKCS1_SHA512WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA512 {
        Some(Sha512::digest(der).to_vec())
    } else if oid == &OID_PKCS1_SHA224WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA224 {
        Some(Sha224::digest(der).to_vec())
    } else if oid == &OID_PKCS1_SHA256WITHRSA || oid == &OID_SIG_ECDSA_WITH_SHA256
        || oid == &OID_PKCS1_SHA1WITHRSA || oid == &OID_PKCS1_MD5WITHRSAENC || oid == &OID_SHA1_WITH_RSA {
        Some(Sha256::digest(der).to_vec())
    } else {
        None
    }
}

impl Identity {
    /// Handle for triggering live cert/key/CA/CRL reloads on `SIGHUP`.
    pub fn reloadable(&self) -> ReloadableTlsConfig {
        self.reloadable.clone()
    }

    /// Atomically reload TLS material from the configured paths, keeping the previous valid config
    /// on any error.
    pub fn reload(&self) -> Result<()> {
        self.reloadable.reload()
    }

    pub(crate) fn record_endpoint(&self, state: &Arc<Mutex<rustls::ServerConnection>>, endpoint: Option<Vec<u8>>) {
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (weak, _)| weak.strong_count() > 0);
        map.insert(Arc::as_ptr(state) as usize, (Arc::downgrade(state), endpoint));
    }

    pub(crate) fn channel_binding(&self, stream: &Stream) -> Option<Vec<u8>> {
        let Stream::Tls { state, .. } = stream else { return None };
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let (weak, endpoint) = map.get(&(Arc::as_ptr(state) as usize))?;
        (weak.strong_count() > 0 && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(state)))
            .then(|| endpoint.clone())
            .flatten()
    }

    pub(crate) fn client_policy(&self) -> Option<ClientCert> {
        match &self.client {
            Some((ClientMode::Listener(policy), _)) => Some(*policy),
            _ => None,
        }
    }

    pub(crate) fn per_rule(&self) -> bool {
        matches!(self.client, Some((ClientMode::PerRule, _)))
    }

    pub(crate) fn settings(&self) -> [(String, String); 7] {
        [
            ("ssl".into(), "on".into()),
            ("ssl_cert_file".into(), self.cert.clone()),
            ("ssl_key_file".into(), self.key.clone()),
            ("ssl_min_protocol_version".into(), self.minimum.clone()),
            ("ssl_ca_file".into(), self.client.as_ref().map(|(_, path)| path.clone()).unwrap_or_default()),
            ("ssl_crl_file".into(), self.crl.clone().unwrap_or_default()),
            ("ssl_library".into(), "rustls".into()),
        ]
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TLS server identity")
    }
}

fn invalid(message: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

struct ClientTrust<'a> {
    policy: ClientMode,
    ca: &'a Path,
    crl: Option<&'a Path>,
}

// Accept one current list per issuer. Overlapping lists could make verification
// depend on file order. rustls checks signatures and chain coverage at handshake.
fn revocation_lists(path: &Path) -> Result<Vec<CertificateRevocationListDer<'static>>> {
    let mut lists = Vec::new();
    let mut issuers = std::collections::HashSet::new();
    let now = x509_parser::time::ASN1Time::now();
    for item in CertificateRevocationListDer::pem_file_iter(path).map_err(|_| invalid("cannot open ssl_crl_file"))? {
        let der = item.map_err(|_| invalid("invalid PEM in ssl_crl_file"))?;
        let Ok(([], list)) = x509_parser::parse_x509_crl(der.as_ref()) else {
            return Err(invalid("invalid revocation list in ssl_crl_file"));
        };
        if list.last_update() > now || list.next_update().is_none_or(|end| end <= now) {
            return Err(invalid("ssl_crl_file requires current lists with a future nextUpdate"));
        }
        if !issuers.insert(list.issuer().as_raw().to_vec()) {
            return Err(invalid("duplicate issuer in ssl_crl_file"));
        }
        lists.push(der);
    }
    if lists.is_empty() { return Err(invalid("ssl_crl_file requires at least one PEM revocation list")); }
    Ok(lists)
}

fn build_server_config(
    cert: &Path, key: &Path, minimum: &str, client: Option<&ClientTrust<'_>>,
) -> Result<(rustls::ServerConfig, Option<Vec<u8>>)> {
    let versions = match minimum {
        "TLSv1.3" => &[&rustls::version::TLS13][..],
        "TLSv1.2" => rustls::DEFAULT_VERSIONS,
        _ => return Err(invalid("ssl_min_protocol_version must be TLSv1.2 or TLSv1.3")),
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .map_err(|_| invalid("cannot open ssl_cert_file"))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| invalid("invalid PEM in ssl_cert_file"))?;
    let file = File::open(key).map_err(|_| invalid("cannot open ssl_key_file"))?;
    let meta = file.metadata().map_err(|_| invalid("cannot inspect ssl_key_file"))?;
    if !meta.is_file() {
        return Err(invalid("ssl_key_file must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(invalid("ssl_key_file must be private (chmod 600)"));
        }
    }
    let private_key = PrivateKeyDer::from_pem_reader(BufReader::new(file))
        .map_err(|_| invalid("expected an unencrypted PEM key in ssl_key_file"))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|_| invalid("unsupported TLS version"))?;
    let crl = client.and_then(|trust| trust.crl);
    let builder = if let Some(trust) = client {
        let mut roots = rustls::RootCertStore::empty();
        for item in CertificateDer::pem_file_iter(trust.ca).map_err(|_| invalid("cannot open ssl_ca_file"))? {
            let anchor = item.map_err(|_| invalid("invalid PEM in ssl_ca_file"))?;
            roots.add(anchor).map_err(|_| invalid("invalid certificate in ssl_ca_file"))?;
        }
        if roots.is_empty() { return Err(invalid("ssl_ca_file must contain trusted client CA certificates")); }
        let mut verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
        if matches!(trust.policy, ClientMode::PerRule) {
            verifier = verifier.allow_unauthenticated();
        }
        if let Some(path) = crl {
            verifier = verifier.with_crls(revocation_lists(path)?).enforce_revocation_expiration();
        }
        let verifier = verifier.build().map_err(|_| invalid("unsupported revocation list in ssl_crl_file"))?;
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };
    let endpoint = chain.first().and_then(server_endpoint);
    let mut config = builder
        .with_single_cert(chain, private_key)
        .map_err(|err| invalid("invalid TLS certificate chain or mismatched private key").with_detail(err.to_string()))?;
    if crl.is_some() {
        // Resumed sessions could outlive the list used for the original handshake.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
    }
    config.alpn_protocols = vec![b"postgresql".to_vec()];
    Ok((config, endpoint))
}

impl ServerConfig {
    /// Load and check PEM material once, before any listener starts.
    pub fn require_tls(&mut self, cert: &Path, key: &Path, minimum: &str) -> Result<()> {
        self.configure_tls(cert, key, minimum, None)
    }

    /// Require a client certificate signed by one of the supplied trust anchors.
    pub fn require_mutual_tls(
        &mut self, cert: &Path, key: &Path, minimum: &str, ca: &Path, policy: ClientCert,
    ) -> Result<()> {
        self.configure_tls(cert, key, minimum, Some(ClientTrust { policy: ClientMode::Listener(policy), ca, crl: None }))
    }

    /// Require a current signed revocation list for every issuer in the client chain.
    pub fn require_mutual_tls_with_crl(
        &mut self, cert: &Path, key: &Path, minimum: &str, ca: &Path, policy: ClientCert, crl: &Path,
    ) -> Result<()> {
        self.configure_tls(cert, key, minimum, Some(ClientTrust { policy: ClientMode::Listener(policy), ca, crl: Some(crl) }))
    }

    /// Request a certificate at TLS negotiation. HBA selects whether it is
    /// mandatory after the client supplies its startup database and role.
    pub fn require_hba_tls(
        &mut self, cert: &Path, key: &Path, minimum: &str, ca: &Path, crl: Option<&Path>,
    ) -> Result<()> {
        self.configure_tls(cert, key, minimum, Some(ClientTrust { policy: ClientMode::PerRule, ca, crl }))
    }

    /// Enable optional TLS on TCP listeners (`ssl = on` in `postgresql.conf` / `--ssl-cert` + `--ssl-key`).
    /// Plaintext TCP connections continue to be accepted unless an HBA rule requires `hostssl`.
    pub fn enable_optional_tls(
        &mut self, cert: &Path, key: &Path, minimum: &str, ca: Option<&Path>,
    ) -> Result<()> {
        self.enable_optional_tls_with_crl(cert, key, minimum, ca, None)
    }

    /// Enable optional TLS on TCP listeners with an optional client CA and CRL.
    /// Plaintext TCP connections continue to be accepted unless an HBA rule requires `hostssl`.
    pub fn enable_optional_tls_with_crl(
        &mut self, cert: &Path, key: &Path, minimum: &str, ca: Option<&Path>, crl: Option<&Path>,
    ) -> Result<()> {
        if crl.is_some() && ca.is_none() {
            return Err(invalid("ssl_crl_file requires ssl_ca_file"));
        }
        let trust = ca.map(|ca| ClientTrust { policy: ClientMode::PerRule, ca, crl });
        self.configure_tls_with_policy(TlsPolicy::Optional, cert, key, minimum, trust)
    }

    fn configure_tls(
        &mut self, cert: &Path, key: &Path, minimum: &str, client: Option<ClientTrust<'_>>,
    ) -> Result<()> {
        self.configure_tls_with_policy(TlsPolicy::Required, cert, key, minimum, client)
    }

    fn configure_tls_with_policy(
        &mut self, policy: TlsPolicy, cert: &Path, key: &Path, minimum: &str, client: Option<ClientTrust<'_>>,
    ) -> Result<()> {
        let (config, endpoint) = build_server_config(cert, key, minimum, client.as_ref())?;
        let crl = client.as_ref().and_then(|trust| trust.crl);
        let paths = TlsPaths {
            cert: cert.to_path_buf(),
            key: key.to_path_buf(),
            minimum: minimum.to_owned(),
            client: client.as_ref().map(|trust| (trust.policy, trust.ca.to_path_buf())),
            crl: crl.map(Path::to_path_buf),
        };
        let reloadable = ReloadableTlsConfig {
            active: Arc::new(RwLock::new(TlsSnapshot { config: Arc::new(config), endpoint })),
            reload_mu: Arc::new(Mutex::new(())),
            paths,
        };
        let identity = Identity {
            reloadable,
            endpoints: Arc::new(Mutex::new(HashMap::new())),
            cert: cert.to_string_lossy().into_owned(),
            key: key.to_string_lossy().into_owned(),
            minimum: minimum.to_owned(),
            client: client.map(|trust| (trust.policy, trust.ca.to_string_lossy().into_owned())),
            crl: crl.map(|path| path.to_string_lossy().into_owned()),
        };
        self.tls = policy;
        self.tls_identity = Some(identity);
        Ok(())
    }
}

// PostgreSQL reports OpenSSL cipher names and symmetric key sizes.
fn cipher_stats(suite: rustls::CipherSuite) -> Result<(&'static str, i32)> {
    use rustls::CipherSuite::*;
    Ok(match suite {
        TLS13_AES_128_GCM_SHA256 => ("TLS_AES_128_GCM_SHA256", 128),
        TLS13_AES_256_GCM_SHA384 => ("TLS_AES_256_GCM_SHA384", 256),
        TLS13_CHACHA20_POLY1305_SHA256 => ("TLS_CHACHA20_POLY1305_SHA256", 256),
        TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => ("ECDHE-RSA-AES128-GCM-SHA256", 128),
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => ("ECDHE-RSA-AES256-GCM-SHA384", 256),
        TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => ("ECDHE-RSA-CHACHA20-POLY1305", 256),
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 => ("ECDHE-ECDSA-AES128-GCM-SHA256", 128),
        TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 => ("ECDHE-ECDSA-AES256-GCM-SHA384", 256),
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 => ("ECDHE-ECDSA-CHACHA20-POLY1305", 256),
        _ => return Err(PgError::internal(format!("unmapped negotiated TLS cipher suite {suite:?}"))),
    })
}

fn display_dn(name: &x509_parser::x509::X509Name<'_>) -> Option<String> {
    use x509_parser::objects::{oid2abbrev, oid_registry};
    let mut text = String::new();
    for attr in name.iter_attributes() {
        let Ok(label) = oid2abbrev(attr.attr_type(), oid_registry()) else { continue };
        let Ok(value) = attr.as_str() else { continue };
        text.push('/');
        text.push_str(label);
        text.push('=');
        for c in value.chars() {
            if c.is_control() { text.extend(c.escape_default()); } else { text.push(c); }
        }
        if text.len() >= 63 {
            text.truncate(text.floor_char_boundary(63));
            break;
        }
    }
    (!text.is_empty()).then_some(text)
}

/// Capture once after authentication. Catalog scans never lock the TLS connection.
pub(crate) fn session_stats(stream: &Stream) -> Result<Option<pgarbor_common::serverstats::TlsStats>> {
    use pgarbor_common::serverstats::TlsStats;
    let Stream::Tls { state, .. } = stream else { return Ok(None) };
    let session = state.lock().map_err(|_| PgError::internal("TLS session unavailable"))?;
    let version = match session.protocol_version() {
        Some(rustls::ProtocolVersion::TLSv1_2) => "TLSv1.2",
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3",
        _ => return Err(PgError::internal("missing negotiated TLS version")),
    };
    let suite = session.negotiated_cipher_suite().ok_or_else(|| PgError::internal("missing negotiated TLS cipher"))?;
    let (cipher, bits) = cipher_stats(suite.suite())?;
    let mut stats = TlsStats { version, cipher, bits, client_dn: None, client_serial: None, issuer_dn: None };
    if let Some(leaf) = session.peer_certificates().and_then(|chain| chain.first()) {
        let Ok(([], cert)) = x509_parser::parse_x509_certificate(leaf.as_ref()) else {
            return Err(PgError::internal("cannot read verified client certificate"));
        };
        stats.client_dn = display_dn(cert.subject());
        stats.issuer_dn = display_dn(cert.issuer());
        stats.client_serial = Some(cert.serial.to_string());
    }
    Ok(Some(stats))
}

// rustls has already checked the chain, client purpose and proof of possession.
// Read only the verified leaf. Never use a subject string, issuer or SAN as a fallback.
pub(crate) fn permits_role(stream: &Stream, policy: ClientCert, role: &str) -> bool {
    let Stream::Tls { state, .. } = stream else { return false };
    let Ok(session) = state.lock() else { return false };
    let Some(leaf) = session.peer_certificates().and_then(|chain| chain.first()) else { return false };
    if policy == ClientCert::VerifyCa { return true; }
    let Ok(([], certificate)) = x509_parser::parse_x509_certificate(leaf.as_ref()) else { return false };
    let mut names = certificate.subject().iter_common_name();
    let Some(name) = names.next().and_then(|cn| cn.as_str().ok()) else { return false };
    !name.is_empty() && names.next().is_none() && name == role
}

// Recompute the remaining startup budget before each blocking syscall, including
// reads within rustls complete_io. An incomplete handshake cannot extend it.
struct Handshake {
    socket: TcpStream,
    deadline: Instant,
}

/// Outcome of TLS negotiation prior to startup packet parsing.
pub(crate) struct AcceptedTls {
    pub(crate) stream: Stream,
    /// True when `GSSENCRequest` was already answered with `N` during TLS negotiation.
    pub(crate) saw_gss: bool,
    /// Any plaintext startup bytes already consumed while inspecting a split header.
    pub(crate) prefetched: Vec<u8>,
}

enum OptionalHeader {
    DirectTls,
    SslRequest { consumed: bool },
    GssEncRequest { consumed: bool },
    Plaintext(Vec<u8>),
}

fn clear_timeouts(socket: &TcpStream) {
    let _ = socket.set_read_timeout(None);
    let _ = socket.set_write_timeout(None);
}

impl Handshake {
    fn remaining(&self) -> io::Result<std::time::Duration> {
        self.deadline.checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero()).ok_or(io::ErrorKind::TimedOut.into())
    }

    fn request(&mut self) -> io::Result<u32> {
        let mut packet = [0; 8];
        self.read_exact(&mut packet)?;
        if packet[..4] != 8u32.to_be_bytes() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]))
    }

    /// Inspect the leading bytes for Optional TLS negotiation without busy-spinning on
    /// split 4-byte or 8-byte TCP segments.
    fn inspect_optional_header(&mut self) -> io::Result<OptionalHeader> {
        let prefix = 8u32.to_be_bytes();
        let mut buf = [0u8; 8];
        self.socket.set_read_timeout(Some(self.remaining()?))?;
        let n = self.socket.peek(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if buf[0] == 0x16 {
            return Ok(OptionalHeader::DirectTls);
        }
        if buf[..n.min(4)] != prefix[..n.min(4)] {
            return Ok(OptionalHeader::Plaintext(Vec::new()));
        }
        let consumed = if n == 8 {
            false
        } else {
            // A partial prefix of `00 00 00 08` arrived; block in the kernel via read_exact
            // bounded by `self.deadline` instead of spinning on MSG_PEEK.
            self.read_exact(&mut buf[..4])?;
            if buf[..4] != prefix {
                return Ok(OptionalHeader::Plaintext(buf[..4].to_vec()));
            }
            self.read_exact(&mut buf[4..8])?;
            true
        };
        if buf[..4] == prefix {
            let code = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            if code == SSL_REQUEST_CODE {
                return Ok(OptionalHeader::SslRequest { consumed });
            }
            if code == GSSENC_REQUEST_CODE {
                return Ok(OptionalHeader::GssEncRequest { consumed });
            }
        }
        Ok(OptionalHeader::Plaintext(if consumed { buf.to_vec() } else { Vec::new() }))
    }
}

impl Read for Handshake {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(Some(self.remaining()?))?;
        self.socket.read(data)
    }
}
impl Write for Handshake {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(Some(self.remaining()?))?;
        self.socket.write(data)
    }
    fn flush(&mut self) -> io::Result<()> { self.socket.flush() }
}

pub(crate) fn accept(stream: Stream, config: &ServerConfig, deadline: Instant) -> io::Result<AcceptedTls> {
    if config.tls == TlsPolicy::Disabled {
        return Ok(AcceptedTls { stream, saw_gss: false, prefetched: Vec::new() });
    }
    if config.tls == TlsPolicy::Optional && !matches!(stream, Stream::Tcp(_)) {
        return Ok(AcceptedTls { stream, saw_gss: false, prefetched: Vec::new() });
    }
    let (Stream::Tcp(socket), Some(identity)) = (stream, &config.tls_identity) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mut transport = Handshake { socket, deadline };
    transport.socket.set_read_timeout(Some(transport.remaining()?))?;
    if config.tls == TlsPolicy::Optional {
        let mut saw_gss = false;
        let (direct, upgraded, prefetched) = loop {
            match transport.inspect_optional_header()? {
                OptionalHeader::DirectTls => break (true, true, Vec::new()),
                OptionalHeader::SslRequest { consumed } => {
                    if !consumed {
                        let _ = transport.request()?;
                    }
                    transport.write_all(b"S")?;
                    break (false, true, Vec::new());
                }
                OptionalHeader::GssEncRequest { consumed } => {
                    if saw_gss {
                        // Let startup_flow see the duplicate GSSENCRequest and return FATAL 08P01.
                        let bytes = if consumed {
                            let mut pkt = [0u8; 8];
                            pkt[..4].copy_from_slice(&8u32.to_be_bytes());
                            pkt[4..8].copy_from_slice(&GSSENC_REQUEST_CODE.to_be_bytes());
                            pkt.to_vec()
                        } else {
                            Vec::new()
                        };
                        break (false, false, bytes);
                    }
                    if !consumed {
                        let _ = transport.request()?;
                    }
                    transport.write_all(b"N")?;
                    saw_gss = true;
                }
                OptionalHeader::Plaintext(bytes) => break (false, false, bytes),
            }
        };
        if !upgraded {
            clear_timeouts(&transport.socket);
            return Ok(AcceptedTls {
                stream: Stream::Tcp(transport.socket),
                saw_gss,
                prefetched,
            });
        }
        let (tls_cfg, endpoint) = identity.reloadable.current_snapshot();
        let mut session = rustls::ServerConnection::new(tls_cfg).map_err(io::Error::other)?;
        session.complete_io(&mut transport)?;
        if session.is_handshaking() || (direct && session.alpn_protocol() != Some(b"postgresql")) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        clear_timeouts(&transport.socket);
        let state = Arc::new(Mutex::new(session));
        identity.record_endpoint(&state, endpoint);
        return Ok(AcceptedTls { stream: Stream::Tls { socket: transport.socket, state }, saw_gss, prefetched: Vec::new() });
    }
    let mut first = [0];
    if transport.socket.peek(&mut first)? == 0 { return Err(io::ErrorKind::UnexpectedEof.into()); }
    let direct = first[0] == 0x16;
    let mut saw_gss = false;
    if !direct {
        let mut request = transport.request()?;
        if request == GSSENC_REQUEST_CODE {
            transport.write_all(b"N")?;
            saw_gss = true;
            request = transport.request()?;
        }
        if request != SSL_REQUEST_CODE { return Err(io::ErrorKind::InvalidData.into()); }
        transport.write_all(b"S")?;
    }
    let (tls_cfg, endpoint) = identity.reloadable.current_snapshot();
    let mut session = rustls::ServerConnection::new(tls_cfg).map_err(io::Error::other)?;
    session.complete_io(&mut transport)?;
    if session.is_handshaking() || (direct && session.alpn_protocol() != Some(b"postgresql")) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    clear_timeouts(&transport.socket);
    let state = Arc::new(Mutex::new(session));
    identity.record_endpoint(&state, endpoint);
    Ok(AcceptedTls { stream: Stream::Tls { socket: transport.socket, state }, saw_gss, prefetched: Vec::new() })
}

#[cfg(test)]
mod tests {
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
}
#[cfg(test)]
#[path = "tls_cipher_tests.rs"]
mod cipher_tests;
