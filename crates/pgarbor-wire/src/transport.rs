//! Socket abstraction over TCP and Unix-domain streams. Fully implemented, frozen (v1).
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

/// An accepted client connection.
// CONTRACT
#[derive(Debug)]
pub enum Stream {
    #[cfg(test)]
    Memory { input: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>, output: std::sync::Arc<std::sync::Mutex<Vec<u8>>> },
    Tcp(TcpStream),
    Tls { socket: TcpStream, state: std::sync::Arc<std::sync::Mutex<rustls::ServerConnection>> },
    TlsClient(Box<crate::tls_client::TlsStream>),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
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
    pub fn try_clone(&self) -> std::io::Result<Stream> {
        match self {
            #[cfg(test)]
            Stream::Memory { input, output } => Ok(Stream::Memory { input: input.clone(), output: output.clone() }),
            Stream::Tcp(s) => Ok(Stream::Tcp(s.try_clone()?)),
            Stream::Tls { socket, state } => Ok(Stream::Tls { socket: socket.try_clone()?, state: state.clone() }),
            Stream::TlsClient(_) => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "cannot clone client TLS stream")),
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
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => s.set_read_timeout(d),
            Stream::TlsClient(s) => s.set_read_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(d),
        }
    }
    pub fn set_write_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        let d = d.map(|d| if d.is_zero() { Duration::from_millis(1) } else { d });
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => s.set_write_timeout(d),
            Stream::TlsClient(s) => s.set_write_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(d),
        }
    }
    /// TCP_NODELAY (no-op on Unix sockets).
    pub fn set_nodelay(&self, on: bool) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => s.set_nodelay(on),
            Stream::TlsClient(s) => s.set_nodelay(on),
            #[cfg(unix)]
            Stream::Unix(_) => Ok(()),
        }
    }
    /// Shut down both directions (wakes a thread blocked in `read` on a clone of this stream).
    pub fn shutdown_both(&self) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => s.shutdown(Shutdown::Both),
            Stream::TlsClient(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
        }
    }
    /// Best-effort check whether the TCP peer has disconnected without consuming buffered bytes.
    ///
    /// Only call this on blocking session sockets: it temporarily switches the socket to
    /// non-blocking mode for a single-byte peek and restores blocking mode before returning.
    pub fn is_peer_disconnected(&self) -> bool {
        struct RestoreBlocking<'a>(&'a TcpStream);
        impl Drop for RestoreBlocking<'_> {
            fn drop(&mut self) {
                let _ = self.0.set_nonblocking(false);
            }
        }
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => false,
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => {
                if s.set_nonblocking(true).is_err() {
                    return false;
                }
                let _guard = RestoreBlocking(s);
                let mut byte = [0u8; 1];
                match s.peek(&mut byte) {
                    Ok(0) => true,
                    Ok(_) => false,
                    Err(e) => matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::NotConnected
                    ),
                }
            }
            Stream::TlsClient(s) => {
                let sock = s.socket();
                if sock.set_nonblocking(true).is_err() {
                    return false;
                }
                let _guard = RestoreBlocking(sock);
                let mut byte = [0u8; 1];
                match sock.peek(&mut byte) {
                    Ok(0) => true,
                    Ok(_) => false,
                    Err(e) => matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::NotConnected
                    ),
                }
            }
            #[cfg(unix)]
            Stream::Unix(_) => false,
        }
    }
    /// The server side of a TCP connection (`inet_server_addr()`); None for Unix sockets.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match self {
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => s.local_addr().ok(),
            Stream::TlsClient(s) => s.local_addr().ok(),
            #[cfg(test)]
            Stream::Memory { .. } => None,
            #[cfg(unix)]
            Stream::Unix(_) => None,
        }
    }
    pub fn peer_info(&self) -> PeerInfo {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => PeerInfo { addr: None, is_unix: true },
            Stream::Tcp(s) | Stream::Tls { socket: s, .. } => PeerInfo { addr: s.peer_addr().ok(), is_unix: false },
            Stream::TlsClient(s) => PeerInfo { addr: s.peer_addr().ok(), is_unix: false },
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
                let mut q=input.lock().map_err(|_|std::io::Error::other("script input poisoned"))?;
                let n=buf.len().min(q.len());for slot in &mut buf[..n] {if let Some(b)=q.pop_front(){*slot=b;}}
                Ok(n)
            },
            Stream::Tcp(s) => s.read(buf),
            Stream::Tls { socket, state } => {
                let mut session = state.lock().map_err(|_| std::io::Error::other("TLS session unavailable"))?;
                rustls::Stream::new(&mut *session, socket).read(buf)
            }
            Stream::TlsClient(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(test)]
            Stream::Memory { output, .. } => {output.lock().map_err(|_|std::io::Error::other("script output poisoned"))?.extend_from_slice(buf);Ok(buf.len())},
            Stream::Tcp(s) => s.write(buf),
            Stream::Tls { socket, state } => {
                let mut session = state.lock().map_err(|_| std::io::Error::other("TLS session unavailable"))?;
                rustls::Stream::new(&mut *session, socket).write(buf)
            }
            Stream::TlsClient(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(test)]
            Stream::Memory { .. } => Ok(()),
            Stream::Tcp(s) => s.flush(),
            Stream::Tls { socket, state } => {
                let mut session = state.lock().map_err(|_| std::io::Error::other("TLS session unavailable"))?;
                rustls::Stream::new(&mut *session, socket).flush()
            }
            Stream::TlsClient(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

#[cfg(test)]
pub(crate) fn scripted(input: Vec<u8>) -> (Stream, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    let output=std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    (Stream::Memory {input:std::sync::Arc::new(std::sync::Mutex::new(input.into())),output:output.clone()},output)
}
