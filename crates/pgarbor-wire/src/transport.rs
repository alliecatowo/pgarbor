//! Socket abstraction over TCP, TLS, and Unix-domain streams.
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ServerConnection, StreamOwned};

use crate::tls::TlsConnectionInfo;

/// Cloneable shared handle over a single TLS-wrapped TCP session so `FrameReader` and `FrameWriter`
/// inside `ConnIo` share one `rustls::ServerConnection` while control operations use a cloned fd.
pub struct SharedTlsStream {
    inner: Arc<Mutex<StreamOwned<ServerConnection, TcpStream>>>,
    control: TcpStream,
    info: TlsConnectionInfo,
}

impl std::fmt::Debug for SharedTlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedTlsStream")
            .field("peer", &self.control.peer_addr().ok())
            .field("version", &self.info.version)
            .field("cipher", &self.info.cipher)
            .finish_non_exhaustive()
    }
}

/// An accepted client connection.
// CONTRACT
pub enum Stream {
    #[cfg(test)]
    Memory { input: Arc<Mutex<std::collections::VecDeque<u8>>>, output: Arc<Mutex<Vec<u8>>> },
    Tcp(TcpStream),
    /// Single-owner TLS stream over TCP (updated by `contracts/amendments/wire-tls.md`).
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
    /// Cloneable shared TLS stream used after in-place `SSLRequest` upgrade in `ConnIo`.
    TlsShared(SharedTlsStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => f.debug_struct("Stream::Memory").finish_non_exhaustive(),
            Stream::Tcp(s) => f.debug_tuple("Stream::Tcp").field(s).finish(),
            Stream::Tls(s) => f.debug_struct("Stream::Tls").field("peer", &s.sock.peer_addr().ok()).finish_non_exhaustive(),
            Stream::TlsShared(s) => f.debug_tuple("Stream::TlsShared").field(s).finish(),
            #[cfg(unix)]
            Stream::Unix(s) => f.debug_tuple("Stream::Unix").field(s).finish(),
        }
    }
}

/// Who is on the other end (used by the auth policy and `client_addr`/`client_port` of the session).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    /// `None` for Unix-domain connections.
    pub addr: Option<SocketAddr>,
    pub is_unix: bool,
}

impl PeerInfo {
    /// True for Unix sockets and for 127.0.0.0/8, ::1 (and IPv4-mapped loopback) TCP peers.
    pub fn is_local(&self) -> bool {
        match self.addr {
            None => self.is_unix,
            Some(a) => match a.ip() {
                std::net::IpAddr::V4(v4) => v4.is_loopback(),
                std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v| v.is_loopback()),
            },
        }
    }
    /// `client_addr` for `SessionOptions` (`None` for Unix sockets, as in `pg_stat_activity`).
    pub fn client_addr(&self) -> Option<String> {
        self.addr.map(|a| a.ip().to_string())
    }
    pub fn client_port(&self) -> Option<i32> {
        self.addr.map(|a| i32::from(a.port()))
    }
}

impl Stream {
    /// Wrap a completed `rustls::StreamOwned` into a cloneable `Stream::TlsShared`.
    pub fn shared_tls(tls: StreamOwned<ServerConnection, TcpStream>) -> std::io::Result<Stream> {
        let control = tls.sock.try_clone()?;
        let info = TlsConnectionInfo::from_server_connection(&tls.conn)
            .ok_or_else(|| std::io::Error::other("TLS handshake did not negotiate a protocol version"))?;
        Ok(Stream::TlsShared(SharedTlsStream {
            inner: Arc::new(Mutex::new(tls)),
            control,
            info,
        }))
    }

    /// True if this stream is encrypted with TLS.
    pub fn is_tls(&self) -> bool {
        matches!(self, Stream::Tls(_) | Stream::TlsShared(_))
    }

    /// Negotiated TLS metadata for this connection, or `None` if plaintext/Unix.
    pub fn tls_info(&self) -> Option<TlsConnectionInfo> {
        match self {
            Stream::Tls(s) => TlsConnectionInfo::from_server_connection(&s.conn),
            Stream::TlsShared(s) => Some(s.info.clone()),
            _ => None,
        }
    }

    pub fn try_clone(&self) -> std::io::Result<Stream> {
        match self {
            #[cfg(test)]
            Stream::Memory { input, output } => Ok(Stream::Memory { input: input.clone(), output: output.clone() }),
            Stream::Tcp(s) => Ok(Stream::Tcp(s.try_clone()?)),
            Stream::Tls(_) => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "single-owner TLS stream cannot be cloned; use Stream::TlsShared",
            )),
            Stream::TlsShared(s) => Ok(Stream::TlsShared(SharedTlsStream {
                inner: Arc::clone(&s.inner),
                control: s.control.try_clone()?,
                info: s.info.clone(),
            })),
            #[cfg(unix)]
            Stream::Unix(s) => Ok(Stream::Unix(s.try_clone()?)),
        }
    }
    /// `None` = block forever. A zero duration is rejected by std, so it is mapped to 1 ms.
    pub fn set_read_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        let d = d.map(|d| if d.is_zero() { Duration::from_millis(1) } else { d });
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.set_read_timeout(d),
            Stream::Tls(s) => s.sock.set_read_timeout(d),
            Stream::TlsShared(s) => s.control.set_read_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(d),
        }
    }
    pub fn set_write_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        let d = d.map(|d| if d.is_zero() { Duration::from_millis(1) } else { d });
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.set_write_timeout(d),
            Stream::Tls(s) => s.sock.set_write_timeout(d),
            Stream::TlsShared(s) => s.control.set_write_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(d),
        }
    }
    /// TCP_NODELAY (no-op on Unix sockets).
    pub fn set_nodelay(&self, on: bool) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.set_nodelay(on),
            Stream::Tls(s) => s.sock.set_nodelay(on),
            Stream::TlsShared(s) => s.control.set_nodelay(on),
            #[cfg(unix)]
            Stream::Unix(_) => Ok(()),
        }
    }
    /// Shut down both directions (wakes a thread blocked in `read` on a clone of this stream).
    pub fn shutdown_both(&self) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
            Stream::Tls(s) => s.sock.shutdown(Shutdown::Both),
            Stream::TlsShared(s) => s.control.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
        }
    }
    /// The server side of a TCP/TLS connection (`inet_server_addr()`); None for Unix sockets.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match self {
            Stream::Tcp(s) => s.local_addr().ok(),
            Stream::Tls(s) => s.sock.local_addr().ok(),
            Stream::TlsShared(s) => s.control.local_addr().ok(),
            _ => None,
        }
    }
    pub fn peer_info(&self) -> PeerInfo {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => PeerInfo { addr: None, is_unix: true },
            Stream::Tcp(s) => PeerInfo { addr: s.peer_addr().ok(), is_unix: false },
            Stream::Tls(s) => PeerInfo { addr: s.sock.peer_addr().ok(), is_unix: false },
            Stream::TlsShared(s) => PeerInfo { addr: s.control.peer_addr().ok(), is_unix: false },
            #[cfg(unix)]
            Stream::Unix(_) => PeerInfo { addr: None, is_unix: true },
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(test)]
            Stream::Memory { input, .. } => {
                let mut q = input.lock().map_err(|_| std::io::Error::other("script input poisoned"))?;
                let n = buf.len().min(q.len());
                for slot in &mut buf[..n] {
                    if let Some(b) = q.pop_front() {
                        *slot = b;
                    }
                }
                Ok(n)
            }
            Stream::Tcp(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            Stream::TlsShared(s) => s
                .inner
                .lock()
                .map_err(|_| std::io::Error::other("TLS stream lock poisoned"))?
                .read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(test)]
            Stream::Memory { output, .. } => {
                output
                    .lock()
                    .map_err(|_| std::io::Error::other("script output poisoned"))?
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            Stream::Tcp(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            Stream::TlsShared(s) => s
                .inner
                .lock()
                .map_err(|_| std::io::Error::other("TLS stream lock poisoned"))?
                .write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            Stream::TlsShared(s) => s
                .inner
                .lock()
                .map_err(|_| std::io::Error::other("TLS stream lock poisoned"))?
                .flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

#[cfg(test)]
pub(crate) fn scripted(input: Vec<u8>) -> (Stream, Arc<Mutex<Vec<u8>>>) {
    let output = Arc::new(Mutex::new(Vec::new()));
    (
        Stream::Memory {
            input: Arc::new(Mutex::new(input.into())),
            output: output.clone(),
        },
        output,
    )
}
