// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Synchronous TLS client built on `rustls` (`aws_lc_rs`) for PostgreSQL wire connections
//! (`sslmode=disable|prefer|require|verify-ca|verify-full`) and HTTPS OCI registries.
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor_common::{PgError, Result, SqlState};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{aws_lc_rs, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, ProtocolVersion, RootCertStore, SignatureScheme, StreamOwned};

use crate::consts::SSL_REQUEST_CODE;
use crate::transport::Stream;

/// Standard OS CA bundle paths probed when `verify-ca` / `verify-full` has no explicit `sslrootcert`.
const SYSTEM_CA_PATHS: &[&str] = &[
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/certs/ca-bundle.crt",
];

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// PostgreSQL client `sslmode` values matching `libpq` semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SslMode {
    /// Never negotiate TLS; send startup packet in plaintext.
    #[default]
    Disable,
    /// Send `SSLRequest`; upgrade to TLS (`require` semantics) if accepted, else fall back to plaintext.
    Prefer,
    /// Require TLS encryption. Verifies CA chain only when `root_cert` is provided (matching `libpq`).
    Require,
    /// Require TLS encryption and verify the server certificate chain against `root_cert` or OS CAs.
    VerifyCa,
    /// Require TLS encryption, verify the certificate chain, and verify the hostname/IP SAN.
    VerifyFull,
}

impl SslMode {
    /// Parse a libpq `sslmode` string (ASCII case-insensitive). Unknown values fail with `22023`.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.eq_ignore_ascii_case("disable") {
            Ok(Self::Disable)
        } else if raw.eq_ignore_ascii_case("prefer") {
            Ok(Self::Prefer)
        } else if raw.eq_ignore_ascii_case("require") {
            Ok(Self::Require)
        } else if raw.eq_ignore_ascii_case("verify-ca") {
            Ok(Self::VerifyCa)
        } else if raw.eq_ignore_ascii_case("verify-full") {
            Ok(Self::VerifyFull)
        } else {
            Err(invalid(format!(
                "invalid sslmode \"{raw}\" (expected disable, prefer, require, verify-ca, or verify-full)"
            )))
        }
    }

    /// Canonical lowercase libpq name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

/// Options controlling client-side TLS negotiation and verification.
#[derive(Clone, Debug)]
pub struct TlsClientOptions {
    pub sslmode: SslMode,
    pub root_cert: Option<PathBuf>,
    pub server_name: Option<String>,
    pub timeout: Duration,
}

impl Default for TlsClientOptions {
    fn default() -> Self {
        Self {
            sslmode: SslMode::Disable,
            root_cert: None,
            server_name: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Synchronous TLS client stream wrapping a `rustls::StreamOwned<ClientConnection, TcpStream>`.
pub struct TlsStream {
    inner: StreamOwned<ClientConnection, TcpStream>,
}

impl std::fmt::Debug for TlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsStream")
            .field("peer_addr", &self.inner.sock.peer_addr().ok())
            .field("protocol_version", &self.protocol_version())
            .finish()
    }
}

impl TlsStream {
    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        let d = d.map(|t| if t.is_zero() { Duration::from_millis(1) } else { t });
        self.inner.sock.set_read_timeout(d)
    }

    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        let d = d.map(|t| if t.is_zero() { Duration::from_millis(1) } else { t });
        self.inner.sock.set_write_timeout(d)
    }

    pub fn set_nodelay(&self, on: bool) -> io::Result<()> {
        self.inner.sock.set_nodelay(on)
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.inner.sock.shutdown(how)
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.sock.local_addr()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.inner.sock.peer_addr()
    }

    pub(crate) fn socket(&self) -> &TcpStream {
        &self.inner.sock
    }

    /// Negotiated TLS protocol version label (e.g. `"TLSv1.3"`, `"TLSv1.2"`).
    pub fn protocol_version(&self) -> Option<&'static str> {
        self.inner.conn.protocol_version().map(|v| match v {
            ProtocolVersion::TLSv1_3 => "TLSv1.3",
            ProtocolVersion::TLSv1_2 => "TLSv1.2",
            ProtocolVersion::TLSv1_1 => "TLSv1.1",
            ProtocolVersion::TLSv1_0 => "TLSv1.0",
            ProtocolVersion::SSLv3 => "SSLv3",
            ProtocolVersion::SSLv2 => "SSLv2",
            _ => "TLS",
        })
    }

    /// True if the peer presented at least one certificate during the TLS handshake.
    pub fn peer_certs_present(&self) -> bool {
        self.inner.conn.peer_certificates().is_some_and(|certs| !certs.is_empty())
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Connects a TCP socket to `host:port`, performs a TLS handshake, and returns a [`TlsStream`].
///
/// Strips brackets from IPv6 literals. Fails closed if `verify_hostname` is true without `verify_ca`,
/// or if no CA roots are found when `verify_ca` is true.
pub fn connect_tls_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
    root_cert: Option<&Path>,
    verify_hostname: bool,
    verify_ca: bool,
) -> Result<TlsStream> {
    if verify_hostname && !verify_ca {
        return Err(invalid("TLS hostname verification requires CA verification"));
    }
    let clean_host = strip_ipv6_brackets(host);
    let config = build_client_config(root_cert, verify_hostname, verify_ca, b"http/1.1")?;
    let server_name = parse_server_name(clean_host, verify_hostname)?;
    let deadline = Instant::now().checked_add(if timeout.is_zero() { DEFAULT_TIMEOUT } else { timeout });
    let remaining = || -> Result<Duration> {
        match deadline {
            Some(dl) => dl
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| {
                    PgError::io(
                        &format!("TLS connect {clean_host}:{port}"),
                        &io::Error::new(io::ErrorKind::TimedOut, "TLS connect deadline exceeded"),
                    )
                }),
            None => Ok(timeout),
        }
    };
    let (tcp, _addr) = connect_tcp_with_timeout(clean_host, port, remaining()?)?;
    let _ = tcp.set_nodelay(true);
    perform_handshake(tcp, config, server_name, remaining()?)
}

/// Validates HTTP TLS configuration (including `root_cert` PEM loading) before network I/O.
pub fn validate_http_tls_config(
    host: &str,
    root_cert: Option<&Path>,
    verify_hostname: bool,
    verify_ca: bool,
) -> Result<()> {
    if verify_hostname && !verify_ca {
        return Err(invalid("TLS hostname verification requires CA verification"));
    }
    let clean_host = strip_ipv6_brackets(host);
    let _ = build_client_config(root_cert, verify_hostname, verify_ca, b"http/1.1")?;
    let _ = parse_server_name(clean_host, verify_hostname)?;
    Ok(())
}

/// Upgrades an already-connected TCP stream to HTTP/1.1 TLS (reusing caller DNS resolution).
pub fn upgrade_http_tls(
    tcp: TcpStream,
    host: &str,
    timeout: Duration,
    root_cert: Option<&Path>,
    verify_hostname: bool,
    verify_ca: bool,
) -> Result<TlsStream> {
    if verify_hostname && !verify_ca {
        return Err(invalid("TLS hostname verification requires CA verification"));
    }
    let clean_host = strip_ipv6_brackets(host);
    let config = build_client_config(root_cert, verify_hostname, verify_ca, b"http/1.1")?;
    let server_name = parse_server_name(clean_host, verify_hostname)?;
    let _ = tcp.set_nodelay(true);
    perform_handshake(tcp, config, server_name, timeout)
}

/// Upgrades an already-connected TCP stream to TLS (e.g. after PostgreSQL `SSLRequest` returns `b'S'`).
pub fn upgrade_tcp_tls(tcp: TcpStream, host: &str, opts: &TlsClientOptions) -> Result<TlsStream> {
    let (verify_ca, verify_hostname) = match opts.sslmode {
        SslMode::Disable => return Err(invalid("cannot upgrade TCP stream to TLS with sslmode=disable")),
        SslMode::Prefer | SslMode::Require => (opts.root_cert.is_some(), false),
        SslMode::VerifyCa => (true, false),
        SslMode::VerifyFull => (true, true),
    };
    let name_raw = opts.server_name.as_deref().unwrap_or(host);
    let clean_name = strip_ipv6_brackets(name_raw);
    let config = build_client_config(opts.root_cert.as_deref(), verify_hostname, verify_ca, b"postgresql")?;
    let server_name = parse_server_name(clean_name, verify_hostname)?;
    perform_handshake(tcp, config, server_name, opts.timeout)
}

/// Negotiates PostgreSQL `SSLRequest` on a fresh TCP stream according to `opts.sslmode`.
pub(crate) fn negotiate_pg_ssl(mut tcp: TcpStream, host: &str, opts: &TlsClientOptions) -> Result<Stream> {
    if opts.sslmode == SslMode::Disable {
        return Ok(Stream::Tcp(tcp));
    }
    let timeout = if opts.timeout.is_zero() { DEFAULT_TIMEOUT } else { opts.timeout };
    tcp.set_read_timeout(Some(timeout)).map_err(client_io)?;
    tcp.set_write_timeout(Some(timeout)).map_err(client_io)?;

    let mut req = [0u8; 8];
    req[..4].copy_from_slice(&8u32.to_be_bytes());
    req[4..8].copy_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    tcp.write_all(&req).map_err(client_io)?;
    tcp.flush().map_err(client_io)?;

    let mut resp = [0u8; 1];
    tcp.read_exact(&mut resp).map_err(client_io)?;
    match resp[0] {
        b'S' => Ok(Stream::TlsClient(Box::new(upgrade_tcp_tls(tcp, host, opts)?))),
        b'N' => {
            if opts.sslmode == SslMode::Prefer {
                Ok(Stream::Tcp(tcp))
            } else {
                Err(PgError::new(
                    SqlState::CONNECTION_FAILURE,
                    format!("server does not support SSL, but sslmode={} requires it", opts.sslmode.as_str()),
                ))
            }
        }
        other => Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("unexpected response byte 0x{other:02x} to SSLRequest"),
        )),
    }
}

/// Resolves `host:port` (handling IPv6 brackets and literal IPs) and connects within `timeout`.
pub(crate) fn connect_tcp_with_timeout(host: &str, port: u16, timeout: Duration) -> Result<(TcpStream, SocketAddr)> {
    if timeout.is_zero() {
        return Err(invalid("TLS/TCP connect timeout must be greater than 0"));
    }
    let clean = strip_ipv6_brackets(host);
    if clean.is_empty() {
        return Err(invalid("host must not be empty"));
    }
    let addrs: Vec<SocketAddr> = if let Ok(ip) = clean.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (clean, port)
            .to_socket_addrs()
            .map_err(|e| PgError::io(&format!("resolve {clean}:{port}"), &e))?
            .collect()
    };
    if addrs.is_empty() {
        return Err(PgError::new(
            SqlState::CONNECTION_FAILURE,
            format!("could not resolve host \"{clean}\""),
        ));
    }
    let deadline = Instant::now().checked_add(timeout);
    let mut last_err = None;
    for addr in addrs {
        let rem = match deadline {
            Some(dl) => match dl.checked_duration_since(Instant::now()) {
                Some(r) if !r.is_zero() => r,
                _ => {
                    return Err(PgError::io(
                        &format!("connect {clean}:{port}"),
                        &io::Error::new(io::ErrorKind::TimedOut, "connect deadline exceeded"),
                    ));
                }
            },
            None => timeout,
        };
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(sock) => return Ok((sock, addr)),
            Err(e) => last_err = Some(e),
        }
    }
    let err = last_err.unwrap_or_else(|| io::Error::other("no reachable address"));
    Err(PgError::io(&format!("connect {clean}:{port}"), &err))
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
}

fn parse_server_name(clean_host: &str, verify_hostname: bool) -> Result<ServerName<'static>> {
    if let Ok(sn) = ServerName::try_from(clean_host.to_owned()) {
        return Ok(sn);
    }
    if verify_hostname {
        return Err(invalid(format!("invalid TLS server name \"{clean_host}\"")));
    }
    ServerName::try_from("localhost")
        .map_err(|_| invalid("internal fallback server name invalid"))
}

fn load_root_store(root_cert: Option<&Path>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = root_cert {
        let iter = CertificateDer::pem_file_iter(path)
            .map_err(|e| invalid(format!("cannot open sslrootcert \"{}\": {e}", path.display())))?;
        for item in iter {
            let cert = item
                .map_err(|e| invalid(format!("invalid PEM in sslrootcert \"{}\": {e}", path.display())))?;
            roots
                .add(cert)
                .map_err(|e| invalid(format!("invalid certificate in sslrootcert \"{}\": {e}", path.display())))?;
        }
        if roots.is_empty() {
            return Err(invalid(format!("sslrootcert \"{}\" contains no CA certificates", path.display())));
        }
        return Ok(roots);
    }
    for candidate in SYSTEM_CA_PATHS {
        let path = Path::new(candidate);
        let iter = match CertificateDer::pem_file_iter(path) {
            Ok(it) => it,
            Err(_) => continue,
        };
        let certs: Vec<CertificateDer<'static>> = iter.filter_map(std::result::Result::ok).collect();
        let (added, _) = roots.add_parsable_certificates(certs);
        if added > 0 {
            return Ok(roots);
        }
    }
    Err(PgError::new(
        SqlState::CONNECTION_FAILURE,
        format!(
            "no system CA certificate bundle found (checked {}); specify sslrootcert",
            SYSTEM_CA_PATHS.join(", ")
        ),
    ))
}

/// Verifier for `sslmode=verify-ca` (and `sslmode=require` with `sslrootcert`): delegates full
/// chain, expiration, key usage, and signature checks to [`WebPkiServerVerifier`], ignoring only
/// subject-name mismatch errors.
#[derive(Debug)]
struct VerifyCaVerifier {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for VerifyCaVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        match self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Ok(ok) => Ok(ok),
            Err(RustlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            Err(err) => Err(err),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Verifier implementing `libpq`'s `sslmode=require` (without `sslrootcert`): encrypts the
/// transport without validating the server certificate chain against a CA, while still requiring
/// a non-empty certificate and verifying TLS 1.2/1.3 handshake signatures so the peer proves
/// possession of the corresponding private key.
#[derive(Debug)]
struct NoServerCertVerifier {
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for NoServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        if end_entity.is_empty() {
            return Err(RustlsError::NoCertificatesPresented);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn build_client_config(
    root_cert: Option<&Path>,
    verify_hostname: bool,
    verify_ca: bool,
    alpn: &[u8],
) -> Result<Arc<ClientConfig>> {
    if verify_hostname && !verify_ca {
        return Err(invalid("TLS hostname verification requires CA verification"));
    }
    let provider = Arc::new(aws_lc_rs::default_provider());
    let algs = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| invalid(format!("failed to configure TLS protocol versions: {e}")))?;
    let mut config = match (verify_ca, verify_hostname) {
        (true, true) => {
            let roots = Arc::new(load_root_store(root_cert)?);
            let verifier = WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|e| invalid(format!("failed to build TLS verifier: {e}")))?;
            builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth()
        }
        (true, false) => {
            let roots = Arc::new(load_root_store(root_cert)?);
            let inner = WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|e| invalid(format!("failed to build TLS verifier: {e}")))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(VerifyCaVerifier { inner }))
                .with_no_client_auth()
        }
        (false, false) => {
            let verifier: Arc<dyn ServerCertVerifier> = if root_cert.is_some() {
                let roots = Arc::new(load_root_store(root_cert)?);
                let inner = WebPkiServerVerifier::builder_with_provider(roots, provider)
                    .build()
                    .map_err(|e| invalid(format!("failed to build TLS verifier: {e}")))?;
                Arc::new(VerifyCaVerifier { inner })
            } else {
                Arc::new(NoServerCertVerifier { algs })
            };
            builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth()
        }
        (false, true) => return Err(invalid("TLS hostname verification requires CA verification")),
    };
    config.alpn_protocols = vec![alpn.to_vec()];
    Ok(Arc::new(config))
}

fn perform_handshake(
    tcp: TcpStream,
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    timeout: Duration,
) -> Result<TlsStream> {
    let conn = ClientConnection::new(config, server_name)
        .map_err(|e| invalid(format!("failed to initialize TLS client connection: {e}")))?;
    let mut stream = StreamOwned::new(conn, tcp);
    let effective_timeout = if timeout.is_zero() { None } else { Some(timeout) };
    let deadline = effective_timeout.and_then(|t| Instant::now().checked_add(t));
    while stream.conn.is_handshaking() {
        if let Some(dl) = deadline {
            let rem = dl.checked_duration_since(Instant::now()).filter(|r| !r.is_zero())
                .ok_or_else(|| {
                    PgError::io(
                        "TLS handshake",
                        &io::Error::new(io::ErrorKind::TimedOut, "TLS handshake deadline exceeded"),
                    )
                })?;
            stream.sock.set_read_timeout(Some(rem)).map_err(client_io)?;
            stream.sock.set_write_timeout(Some(rem)).map_err(client_io)?;
        }
        match stream.conn.complete_io(&mut stream.sock) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(PgError::io("TLS handshake", &e)),
        }
    }
    stream.sock.set_read_timeout(effective_timeout).map_err(client_io)?;
    stream.sock.set_write_timeout(effective_timeout).map_err(client_io)?;
    Ok(TlsStream { inner: stream })
}

fn invalid(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

fn client_io(e: io::Error) -> PgError {
    PgError::io("TLS client", &e)
}

#[cfg(test)]
#[path = "tls_client_tests.rs"]
mod tests;
