// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! TLS session acceptance, startup header peeking, and peer stats, split from `tls.rs`.
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pgarbor_common::{PgError, Result};

use super::ClientCert;
use crate::config::{ServerConfig, TlsPolicy};
use crate::consts::{GSSENC_REQUEST_CODE, SSL_REQUEST_CODE};
use crate::transport::Stream;

// PostgreSQL reports OpenSSL cipher names and symmetric key sizes.
pub(super) fn cipher_stats(suite: rustls::CipherSuite) -> Result<(&'static str, i32)> {
    use rustls::CipherSuite;
    Ok(match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => ("TLS_AES_128_GCM_SHA256", 128),
        CipherSuite::TLS13_AES_256_GCM_SHA384 => ("TLS_AES_256_GCM_SHA384", 256),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => ("TLS_CHACHA20_POLY1305_SHA256", 256),
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => ("ECDHE-RSA-AES128-GCM-SHA256", 128),
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => ("ECDHE-RSA-AES256-GCM-SHA384", 256),
        CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => ("ECDHE-RSA-CHACHA20-POLY1305", 256),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 => ("ECDHE-ECDSA-AES128-GCM-SHA256", 128),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 => ("ECDHE-ECDSA-AES256-GCM-SHA384", 256),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 => ("ECDHE-ECDSA-CHACHA20-POLY1305", 256),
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
