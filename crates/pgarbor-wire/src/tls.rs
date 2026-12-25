//! TLS encryption for PostgreSQL v3 connections (WIRE-13, updated by `contracts/amendments/wire-tls.md`).
//!
//! * When TLS is configured (`ServerConfig::tls_config` is `Some`), TCP `SSLRequest` (`80877103`)
//!   is answered with `b'S'` and upgraded in place via `rustls::ServerConnection`.
//! * When TLS is not configured (or on Unix-domain sockets), `SSLRequest` is answered with `b'N'`,
//!   matching PostgreSQL 18.7 (`backend_startup.c`).
//! * `GSSENCRequest` (`80877104`) is always answered with `b'N'` (GSSAPI encryption is not supported).
//! * Optional client-certificate verification is enabled when `ssl_ca_file` is provided: clients
//!   may omit a certificate unless `require_client_cert` is set, while any presented certificate is
//!   verified against the configured CA roots.
use std::fs::File;
use std::io::{self, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor_common::{PgError, Result, Severity, SqlState};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::CertificateDer;
use rustls::server::WebPkiClientVerifier;
use rustls::{CipherSuite, ProtocolVersion, RootCertStore, ServerConnection, StreamOwned};

use crate::config::{ServerConfig, TlsPolicy};
use crate::error::{WireError, WireResult};

/// Negotiated TLS connection metadata reported by `pg_stat_ssl` and `pg_stat_get_activity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsConnectionInfo {
    pub version: String,
    pub cipher: String,
    pub bits: i32,
    pub client_dn: Option<String>,
    pub client_serial: Option<String>,
    pub issuer_dn: Option<String>,
}

impl TlsConnectionInfo {
    /// Extract protocol version, cipher suite, key strength, and optional verified client
    /// certificate identity from a completed `rustls::ServerConnection`.
    pub fn from_server_connection(conn: &ServerConnection) -> Option<TlsConnectionInfo> {
        let version = match conn.protocol_version()? {
            ProtocolVersion::TLSv1_3 => "TLSv1.3".to_string(),
            ProtocolVersion::TLSv1_2 => "TLSv1.2".to_string(),
            other => format!("{other:?}"),
        };
        let (cipher, bits) = match conn.negotiated_cipher_suite() {
            Some(suite) => {
                let s = suite.suite();
                (cipher_name(s), cipher_bits(s))
            }
            None => ("UNKNOWN".to_string(), 0),
        };
        let (client_dn, client_serial, issuer_dn) = match conn.peer_certificates().and_then(|c| c.first()) {
            Some(cert) => parse_client_cert_fields(cert.as_ref()),
            None => (None, None, None),
        };
        Some(TlsConnectionInfo { version, cipher, bits, client_dn, client_serial, issuer_dn })
    }
}

/// Loaded server TLS configuration backed by `rustls` (ring provider, TLS 1.2 and TLS 1.3).
#[derive(Clone)]
pub struct TlsConfig {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub ca_file: Option<PathBuf>,
    pub require_client_cert: bool,
    server_config: Arc<rustls::ServerConfig>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("cert_file", &self.cert_file)
            .field("key_file", &self.key_file)
            .field("ca_file", &self.ca_file)
            .field("require_client_cert", &self.require_client_cert)
            .finish_non_exhaustive()
    }
}

impl TlsConfig {
    /// Load PEM certificate chain, private key, and optional client CA bundle from disk.
    pub fn from_files(
        cert_file: impl Into<PathBuf>,
        key_file: impl Into<PathBuf>,
        ca_file: Option<PathBuf>,
        require_client_cert: bool,
    ) -> Result<TlsConfig> {
        let cert_file = cert_file.into();
        let key_file = key_file.into();
        let cert_bytes = read_pem_file(&cert_file, "SSL certificate file")?;
        let key_bytes = read_pem_file(&key_file, "SSL private key file")?;
        let ca_bytes = match &ca_file {
            Some(path) => Some(read_pem_file(path, "SSL CA certificate file")?),
            None => None,
        };
        Self::from_pem_inner(cert_file, key_file, ca_file, require_client_cert, &cert_bytes, &key_bytes, ca_bytes.as_deref())
    }

    /// Build a `TlsConfig` directly from in-memory PEM slices (useful for tests).
    pub fn from_pem_bytes(
        cert_pem: &[u8],
        key_pem: &[u8],
        ca_pem: Option<&[u8]>,
        require_client_cert: bool,
    ) -> Result<TlsConfig> {
        Self::from_pem_inner(
            PathBuf::from("<memory:cert>"),
            PathBuf::from("<memory:key>"),
            ca_pem.map(|_| PathBuf::from("<memory:ca>")),
            require_client_cert,
            cert_pem,
            key_pem,
            ca_pem,
        )
    }

    fn from_pem_inner(
        cert_file: PathBuf,
        key_file: PathBuf,
        ca_file: Option<PathBuf>,
        require_client_cert: bool,
        cert_pem: &[u8],
        key_pem: &[u8],
        ca_pem: Option<&[u8]>,
    ) -> Result<TlsConfig> {
        let certs = parse_cert_chain(cert_pem, &cert_file)?;
        if certs.is_empty() {
            return Err(config_error(format!(
                "SSL certificate file \"{}\" contains no certificates",
                cert_file.display()
            )));
        }
        let mut key_reader = BufReader::new(key_pem);
        let key = rustls_pemfile::private_key(&mut key_reader)
            .map_err(|e| config_error(format!("could not load SSL private key file \"{}\": {e}", key_file.display())))?
            .ok_or_else(|| {
                config_error(format!("SSL private key file \"{}\" contains no private key", key_file.display()))
            })?;

        let provider = Arc::new(default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| config_error(format!("could not configure TLS protocol versions: {e}")))?;

        let server_config = match ca_pem {
            Some(bytes) => {
                let ca_display = ca_file.as_deref().unwrap_or_else(|| Path::new("<memory:ca>"));
                let ca_certs = parse_cert_chain(bytes, ca_display)?;
                if ca_certs.is_empty() {
                    return Err(config_error(format!(
                        "SSL CA certificate file \"{}\" contains no certificates",
                        ca_display.display()
                    )));
                }
                let mut roots = RootCertStore::empty();
                for cert in ca_certs {
                    roots.add(cert).map_err(|e| {
                        config_error(format!(
                            "could not add CA certificate from \"{}\": {e}",
                            ca_display.display()
                        ))
                    })?;
                }
                let mut verifier_builder = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
                if !require_client_cert {
                    verifier_builder = verifier_builder.allow_unauthenticated();
                }
                let verifier = verifier_builder.build().map_err(|e| {
                    config_error(format!(
                        "could not build SSL client certificate verifier from \"{}\": {e}",
                        ca_display.display()
                    ))
                })?;
                builder
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(certs, key)
                    .map_err(|e| config_error(format!("invalid SSL certificate/key pair: {e}")))?
            }
            None => {
                if require_client_cert {
                    return Err(config_error(
                        "requiring client certificates needs ssl_ca_file to be configured".to_string(),
                    ));
                }
                builder
                    .with_no_client_auth()
                    .with_single_cert(certs, key)
                    .map_err(|e| config_error(format!("invalid SSL certificate/key pair: {e}")))?
            }
        };

        Ok(TlsConfig {
            cert_file,
            key_file,
            ca_file,
            require_client_cert,
            server_config: Arc::new(server_config),
        })
    }

    pub fn server_config(&self) -> Arc<rustls::ServerConfig> {
        Arc::clone(&self.server_config)
    }

    /// Perform the server-side TLS handshake over `tcp`, respecting `timeout` if given.
    pub fn accept(
        &self,
        mut tcp: TcpStream,
        timeout: Option<Duration>,
    ) -> WireResult<StreamOwned<ServerConnection, TcpStream>> {
        let mut conn = ServerConnection::new(self.server_config())
            .map_err(|e| WireError::fatal(connection_failure(format!("could not initialize TLS connection: {e}"))))?;
        let deadline = timeout.map(|d| Instant::now() + d);
        while conn.is_handshaking() {
            let step_timeout = match deadline {
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(WireError::fatal(PgError::new(
                            SqlState::QUERY_CANCELED,
                            "canceling authentication due to timeout",
                        )));
                    }
                    Some(rem)
                }
                None => None,
            };
            tcp.set_read_timeout(step_timeout)?;
            tcp.set_write_timeout(step_timeout)?;
            match conn.complete_io(&mut tcp) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Err(WireError::fatal(PgError::new(
                            SqlState::QUERY_CANCELED,
                            "canceling authentication due to timeout",
                        )));
                    }
                }
                Err(e) => {
                    return Err(WireError::fatal(connection_failure(format!("could not accept SSL connection: {e}"))));
                }
            }
        }
        tcp.set_read_timeout(None)?;
        tcp.set_write_timeout(None)?;
        Ok(StreamOwned::new(conn, tcp))
    }
}

/// The one-byte answer to `SSLRequest` under `policy`.
pub fn encryption_answer(policy: TlsPolicy) -> u8 {
    match policy {
        TlsPolicy::Disabled => b'N',
        TlsPolicy::Optional | TlsPolicy::Required => b'S',
    }
}

/// The one-byte answer to `SSLRequest` for a concrete listener configuration and socket kind.
/// Unix-domain sockets never negotiate TLS (matching PostgreSQL 18.7).
pub fn encryption_answer_for(cfg: &ServerConfig, is_unix: bool) -> u8 {
    if is_unix || cfg.tls_config.is_none() || cfg.tls == TlsPolicy::Disabled {
        b'N'
    } else {
        b'S'
    }
}

fn read_pem_file(path: &Path, label: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = File::open(path)
        .map_err(|e| config_error(format!("could not open {label} \"{}\": {e}", path.display())))?;
    let reader = BufReader::new(file);
    let mut buf = Vec::new();
    // Cap PEM input at 16 MiB to avoid unbounded allocations on misconfigured paths.
    const MAX_PEM_BYTES: u64 = 16 * 1024 * 1024;
    reader
        .take(MAX_PEM_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| config_error(format!("could not read {label} \"{}\": {e}", path.display())))?;
    if buf.len() as u64 > MAX_PEM_BYTES {
        return Err(config_error(format!("{label} \"{}\" exceeds 16 MiB limit", path.display())));
    }
    Ok(buf)
}

fn parse_cert_chain(pem: &[u8], path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let mut reader = BufReader::new(pem);
    let mut out = Vec::new();
    for item in rustls_pemfile::certs(&mut reader) {
        let cert = item.map_err(|e| {
            config_error(format!("could not parse SSL certificate in \"{}\": {e}", path.display()))
        })?;
        out.push(cert);
    }
    Ok(out)
}

fn config_error(message: String) -> PgError {
    PgError::new(SqlState::CONFIG_FILE_ERROR, message)
}

fn connection_failure(message: String) -> PgError {
    PgError::new(SqlState(*b"08006"), message).with_severity(Severity::Fatal)
}

fn cipher_name(suite: CipherSuite) -> String {
    match suite {
        CipherSuite::TLS13_AES_256_GCM_SHA384 => "TLS_AES_256_GCM_SHA384".to_string(),
        CipherSuite::TLS13_AES_128_GCM_SHA256 => "TLS_AES_128_GCM_SHA256".to_string(),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => "TLS_CHACHA20_POLY1305_SHA256".to_string(),
        other => other.as_str().map(str::to_string).unwrap_or_else(|| format!("{other:?}")),
    }
}

fn cipher_bits(suite: CipherSuite) -> i32 {
    let name = suite.as_str().unwrap_or("");
    if name.contains("256") || name.contains("CHACHA20") {
        256
    } else if name.contains("128") {
        128
    } else {
        0
    }
}

/// Extract `(subject_dn, serial_decimal, issuer_dn)` from a DER-encoded X.509 certificate.
/// Uses bounded slice parsing with zero panics; returns `None` for any field that fails to parse.
fn parse_client_cert_fields(der: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Some((0x30, cert_body, _)) = read_tlv(der) else {
        return (None, None, None);
    };
    let Some((0x30, mut tbs, _)) = read_tlv(cert_body) else {
        return (None, None, None);
    };
    // Optional explicit [0] version.
    if let Some((0xa0, _, rest)) = read_tlv(tbs) {
        tbs = rest;
    }
    // serialNumber INTEGER.
    let Some((0x02, serial_bytes, rest)) = read_tlv(tbs) else {
        return (None, None, None);
    };
    let serial = format_unsigned_be_decimal(serial_bytes);
    // signature AlgorithmIdentifier.
    let Some((0x30, _, rest)) = read_tlv(rest) else {
        return (None, serial, None);
    };
    // issuer Name.
    let Some((0x30, issuer_body, rest)) = read_tlv(rest) else {
        return (None, serial, None);
    };
    let issuer_dn = format_x509_name(issuer_body);
    // validity Validity.
    let Some((0x30, _, rest)) = read_tlv(rest) else {
        return (None, serial, issuer_dn);
    };
    // subject Name.
    let Some((0x30, subject_body, _)) = read_tlv(rest) else {
        return (None, serial, issuer_dn);
    };
    let subject_dn = format_x509_name(subject_body);
    (subject_dn, serial, issuer_dn)
}

fn read_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if len_byte < 0x80 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > std::mem::size_of::<usize>() {
            return None;
        }
        let len_bytes = input.get(2..2 + count)?;
        let mut val = 0usize;
        for &b in len_bytes {
            val = val.checked_shl(8)?.checked_add(usize::from(b))?;
        }
        (val, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    let body = input.get(hdr_len..end)?;
    let rest = input.get(end..)?;
    Some((tag, body, rest))
}

fn format_unsigned_be_decimal(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let trimmed = bytes.iter().position(|&b| b != 0).map_or(&bytes[bytes.len() - 1..], |i| &bytes[i..]);
    let mut digits = vec![0u8];
    for &byte in trimmed {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            let v = u32::from(*d) * 256 + carry;
            *d = (v % 10) as u8;
            carry = v / 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    let s: String = digits.into_iter().rev().map(|d| (b'0' + d) as char).collect();
    Some(s)
}

fn format_x509_name(mut body: &[u8]) -> Option<String> {
    let mut parts = Vec::new();
    while !body.is_empty() {
        let (0x31, mut rdn, rest) = read_tlv(body)? else {
            return None;
        };
        body = rest;
        while !rdn.is_empty() {
            let (0x30, atv, rdn_rest) = read_tlv(rdn)? else {
                return None;
            };
            rdn = rdn_rest;
            let (0x06, oid_bytes, val_tlv) = read_tlv(atv)? else {
                return None;
            };
            let (val_tag, val_bytes, _) = read_tlv(val_tlv)?;
            let attr = match oid_bytes {
                [0x55, 0x04, 0x03] => "CN",
                [0x55, 0x04, 0x06] => "C",
                [0x55, 0x04, 0x07] => "L",
                [0x55, 0x04, 0x08] => "ST",
                [0x55, 0x04, 0x0a] => "O",
                [0x55, 0x04, 0x0b] => "OU",
                [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x01] => "emailAddress",
                _ => continue,
            };
            let value = match val_tag {
                // UTF8String, PrintableString, IA5String, TeletexString, NumericString.
                0x0c | 0x13 | 0x16 | 0x14 | 0x12 => std::str::from_utf8(val_bytes).ok()?.to_string(),
                _ => continue,
            };
            parts.push(format!("/{attr}={value}"));
        }
    }
    (!parts.is_empty()).then(|| parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encryption_answer_reflects_policy_and_unix_sockets() {
        assert_eq!(encryption_answer(TlsPolicy::Disabled), b'N');
        assert_eq!(encryption_answer(TlsPolicy::Optional), b'S');
        assert_eq!(encryption_answer(TlsPolicy::Required), b'S');

        let cfg = ServerConfig::loopback("main");
        assert_eq!(encryption_answer_for(&cfg, false), b'N');
        assert_eq!(encryption_answer_for(&cfg, true), b'N');
    }

    #[test]
    fn decimal_serial_conversion_handles_large_values() {
        assert_eq!(format_unsigned_be_decimal(&[0x00]).as_deref(), Some("0"));
        assert_eq!(format_unsigned_be_decimal(&[0x00, 0x2a]).as_deref(), Some("42"));
        assert_eq!(format_unsigned_be_decimal(&[0x01, 0x00]).as_deref(), Some("256"));
        assert_eq!(
            format_unsigned_be_decimal(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]).as_deref(),
            Some("18446744073709551616")
        );
        assert_eq!(format_unsigned_be_decimal(&[]), None);
    }
}
