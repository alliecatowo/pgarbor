// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Mandatory TCP encryption. The registry holds a raw shutdown handle, but the frame
//! reader and writer share one TLS session. Never feed pre-handshake bytes to framing.
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pgarbor_common::{PgError, Result, SqlState};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

use crate::config::{ServerConfig, TlsPolicy};
use crate::consts::{GSSENC_REQUEST_CODE, SSL_REQUEST_CODE};
use crate::transport::Stream;

#[derive(Clone)]
pub struct Identity {
    config: Arc<rustls::ServerConfig>,
    cert: String,
    key: String,
    minimum: String,
}

impl Identity {
    pub(crate) fn settings(&self) -> [(String, String); 5] {
        [
            ("ssl".into(), "on".into()),
            ("ssl_cert_file".into(), self.cert.clone()),
            ("ssl_key_file".into(), self.key.clone()),
            ("ssl_min_protocol_version".into(), self.minimum.clone()),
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

impl ServerConfig {
    /// Load and check PEM material once, before any listener starts.
    pub fn require_tls(&mut self, cert: &Path, key: &Path, minimum: &str) -> Result<()> {
        self.tls = TlsPolicy::Required;
        self.tls_identity = None;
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
        let mut config = rustls::ServerConfig::builder_with_provider(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_protocol_versions(versions)
            .map_err(|_| invalid("unsupported TLS version"))?
            .with_no_client_auth()
            .with_single_cert(chain, private_key)
            .map_err(|_| invalid("invalid TLS certificate chain or mismatched private key"))?;
        config.alpn_protocols = vec![b"postgresql".to_vec()];
        self.tls_identity = Some(Identity {
            config: Arc::new(config),
            cert: cert.to_string_lossy().into_owned(),
            key: key.to_string_lossy().into_owned(),
            minimum: minimum.to_owned(),
        });
        Ok(())
    }
}

// Recompute the remaining startup budget before each blocking syscall, including
// reads within rustls complete_io. An incomplete handshake cannot extend it.
struct Handshake {
    socket: TcpStream,
    deadline: Instant,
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

pub(crate) fn accept(stream: Stream, config: &ServerConfig, deadline: Instant) -> io::Result<Stream> {
    if config.tls == TlsPolicy::Disabled { return Ok(stream); }
    let (Stream::Tcp(socket), Some(identity)) = (stream, &config.tls_identity) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mut transport = Handshake { socket, deadline };
    transport.socket.set_read_timeout(Some(transport.remaining()?))?;
    let mut first = [0];
    if transport.socket.peek(&mut first)? == 0 { return Err(io::ErrorKind::UnexpectedEof.into()); }
    let direct = first[0] == 0x16;
    if !direct {
        let mut request = transport.request()?;
        if request == GSSENC_REQUEST_CODE {
            transport.write_all(b"N")?;
            request = transport.request()?;
        }
        if request != SSL_REQUEST_CODE { return Err(io::ErrorKind::InvalidData.into()); }
        transport.write_all(b"S")?;
    }
    let mut session = rustls::ServerConnection::new(identity.config.clone()).map_err(io::Error::other)?;
    session.complete_io(&mut transport)?;
    if session.is_handshaking() || (direct && session.alpn_protocol() != Some(b"postgresql")) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    transport.socket.set_write_timeout(Some(transport.remaining()?))?;
    Ok(Stream::Tls { socket: transport.socket, state: Arc::new(Mutex::new(session)) })
}
