//! Listening sockets and accept loops (lease WIR-18). PG: `libpq/pqcomm.c` (`StreamServerPort`,
//! `StreamConnection`), `postmaster/postmaster.c` (`ServerLoop`).
//!
//! ## Binding ([`bind_all`])
//! For each `ListenAddr` in `ServerConfig::listen`:
//! * `Tcp{host, port}`: `std::net::TcpListener::bind((host, port))` (resolve `localhost` to
//!   `127.0.0.1`; IPv6 literal hosts may be bracketed). `port == 0` -> OS picks; the real address is
//!   `listener.local_addr()`. Set non-blocking. Failure: `PgError` with SQLSTATE `58030` and message
//!   `could not bind {host}:{port}: {os error text}`; when `io::ErrorKind::AddrInUse` the message
//!   is exactly `could not bind {host}:{port}: address in use` (the CLI maps this substring to exit
//!   code 2, see harness-02).
//! * `Unix{dir, port}` (cfg(unix)): path `<dir>/.s.PGSQL.<port>`. Path longer than the platform
//!   limit (`sizeof(sun_path) - 1`: 103 bytes on macOS/iOS/BSD, 107 on Linux):
//!   `58030` `Unix-domain socket path "<path>" is too long (maximum <N> bytes)`. If the file exists:
//!   preserve non-sockets and symlinks. A successful socket probe reports address in use.
//!   Remove only a socket that refuses connection and still has the same device and inode.
//!   Bind, `set_permissions(mode = unix_socket_mode)`, non-blocking. Use a private directory.
//!   On non-unix targets: `0A000` `Unix-domain sockets are not supported on this platform`.
//! * `port == 0` for a Unix listener means "use the first TCP listener's actual port, or 5432".
//!
//! ## Accept loop ([`accept_loop`])
//! One thread per listener. Loop until `shared.is_stopping()`:
//! * non-blocking `accept()`; `WouldBlock` -> OS `poll(POLLIN, 50 ms)` on Unix (1 ms sleep
//!   fallback on non-Unix) so incoming connections wake in microseconds while idle CPU stays 0%
//!   and signals/`shutdown` are observed within 50 ms (a blocking accept is not used because
//!   SA_RESTART signal handlers would never interrupt it); `Interrupted` -> retry; other errors
//!   (e.g. EMFILE) -> sleep 100 ms and continue.
//! * on success: set the accepted socket BLOCKING again (`set_nonblocking(false)`), build a
//!   `Stream`, apply `tcp_nodelay`, take a `shared.threads` permit - none available: drop the socket
//!   immediately (flood protection) - else `thread::Builder::new().name("pgarbor-conn-N")
//!   .spawn(move || connection::serve_connection(..))`. A spawn failure drops the stream.
//!   On exit remove the Unix socket file (only the one this listener created).
use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};

use crate::config::{ListenAddr, ServerConfig};
use crate::shared::Shared;

/// A bound, non-blocking listener plus what it resolved to.
pub struct BoundListener {
    pub tcp: Option<(TcpListener, SocketAddr)>,
    #[cfg(unix)]
    pub unix: Option<(std::os::unix::net::UnixListener, PathBuf)>,
    /// The configured address this listener came from.
    pub spec: ListenAddr,
}

impl BoundListener {
    /// Real TCP address (port resolved).
    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp.as_ref().map(|(_, a)| *a)
    }
    /// Socket file path of a Unix listener.
    pub fn unix_path(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            self.unix.as_ref().map(|(_, p)| p.clone())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// Thread-safe TCP port allocator over an inclusive range (`--branch-ports 5433-5532`),
/// keeping branch-id -> port mappings stable across reconnects and restarts.
#[derive(Debug)]
pub struct BranchPortAllocator {
    start: u16,
    end: u16,
    recorded: Mutex<BTreeMap<String, u16>>,
}

impl BranchPortAllocator {
    pub fn new(start: u16, end: u16) -> Result<Self> {
        if start == 0 || start > end {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{start}-{end}\": expected 1 <= start <= end"),
            ));
        }
        Ok(BranchPortAllocator { start, end, recorded: Mutex::new(BTreeMap::new()) })
    }

    pub fn parse_range(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        let (a, b) = trimmed.split_once('-').ok_or_else(|| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": expected START-END"),
            )
        })?;
        let start = a.trim().parse::<u16>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": bad start port \"{a}\""),
            )
        })?;
        let end = b.trim().parse::<u16>().map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid branch port range \"{spec}\": bad end port \"{b}\""),
            )
        })?;
        Self::new(start, end)
    }

    /// Seed the allocator with previously recorded `branch_id -> port` assignments.
    pub fn with_recorded(self, recorded: BTreeMap<String, u16>) -> Self {
        *self.recorded.lock().unwrap_or_else(|e| e.into_inner()) = recorded;
        self
    }

    pub fn range(&self) -> (u16, u16) {
        (self.start, self.end)
    }

    pub fn port_for(&self, branch_id: &str) -> Option<u16> {
        self.recorded.lock().unwrap_or_else(|e| e.into_inner()).get(branch_id).copied()
    }

    pub fn recorded_ports(&self) -> BTreeMap<String, u16> {
        self.recorded.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn bind_tcp(host: &str, port: u16) -> Result<(TcpListener, SocketAddr)> {
        let bind_host = if host.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { host };
        let bind_host = bind_host.trim_start_matches('[').trim_end_matches(']');
        TcpListener::bind((bind_host, port))
            .and_then(|listener| {
                let addr = listener.local_addr()?;
                listener.set_nonblocking(true)?;
                Ok((listener, addr))
            })
            .map_err(|e| {
                let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!("could not bind {host}:{port}: address in use")
                } else {
                    format!("could not bind {host}:{port}: {e}")
                };
                PgError::new(SqlState::IO_ERROR, msg)
            })
    }

    /// Bind a non-blocking TCP listener for `branch_id`. Reuses its recorded port when present
    /// (failing explicitly if that recorded port is occupied instead of silently moving it);
    /// otherwise selects and records the lowest free port in `[start, end]`.
    pub fn allocate_and_bind(&self, branch_id: &str, host: &str) -> Result<(TcpListener, SocketAddr)> {
        let mut map = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&port) = map.get(branch_id)
            && port >= self.start
            && port <= self.end
        {
            return Self::bind_tcp(host, port);
        }
        let used: BTreeSet<u16> = map.values().copied().collect();
        for port in self.start..=self.end {
            if used.contains(&port) {
                continue;
            }
            match Self::bind_tcp(host, port) {
                Ok((listener, addr)) => {
                    map.insert(branch_id.to_string(), port);
                    return Ok((listener, addr));
                }
                Err(e) if e.message.contains("address in use") => continue,
                Err(e) => return Err(e),
            }
        }
        Err(PgError::new(
            SqlState(*b"53400"),
            format!("no available port in branch port range {}-{}", self.start, self.end),
        ))
    }

    pub fn release(&self, branch_id: &str) -> Option<u16> {
        self.recorded.lock().unwrap_or_else(|e| e.into_inner()).remove(branch_id)
    }
}

/// Bind every configured address (module docs). All-or-nothing: on failure already created
/// listeners/socket files are cleaned up.
pub fn bind_all(cfg: &ServerConfig) -> Result<Vec<BoundListener>> {
    cfg.validate()?;
    let mut bound = Vec::with_capacity(cfg.listen.len());
    let mut first_tcp_port = None;
    let mut bound_first_port_hosts = BTreeSet::new();
    // Resolve TCP ports before binding Unix sockets, then restore configuration order.
    let (tcp, unix): (Vec<_>, Vec<_>) = cfg.listen.iter().enumerate()
        .partition(|(_, spec)| matches!(spec, ListenAddr::Tcp { .. }));
    for (index, spec) in tcp.into_iter().chain(unix) {
        let result = match spec {
            ListenAddr::Tcp { host, port } => {
                let bind_host = if host.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { host.as_str() };
                let bind_host = bind_host.trim_start_matches('[').trim_end_matches(']');
                let bind_port = match (*port, first_tcp_port) {
                    (0, Some(p)) if !bound_first_port_hosts.contains(bind_host) => p,
                    (p, _) => p,
                };
                BranchPortAllocator::bind_tcp(host, bind_port).map(|(listener, addr)| {
                    if first_tcp_port.is_none() || first_tcp_port == Some(addr.port()) {
                        bound_first_port_hosts.insert(bind_host.to_owned());
                    }
                    BoundListener { tcp: Some((listener, addr)), #[cfg(unix)] unix: None, spec: spec.clone() }
                })
            }
            ListenAddr::Unix { dir, port } => bind_unix(dir, if *port == 0 {
                first_tcp_port.unwrap_or(5432)
            } else { *port }, cfg.unix_socket_mode, spec),
        };
        match result {
            Ok(listener) => {
                if first_tcp_port.is_none() {
                    first_tcp_port = listener.tcp_addr().map(|addr| addr.port());
                }
                bound.push((index, listener));
            }
            Err(error) => {
                cleanup_unix_files(bound.iter().map(|(_, listener)| listener));
                return Err(error);
            }
        }
    }
    bound.sort_unstable_by_key(|(index, _)| *index);
    Ok(bound.into_iter().map(|(_, listener)| listener).collect())
}

// Capture before spawning threads. A server can be stopped or its socket
// replaced before the new accept thread gets its first time slice.
pub(crate) struct SocketCleanup {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[cfg(unix)]
fn socket_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_socket().then(|| (meta.dev(), meta.ino()))
}

impl SocketCleanup {
    #[cfg(unix)]
    pub(crate) fn capture(listener: &BoundListener) -> Option<Self> {
        let path = listener.unix_path()?;
        let identity = socket_identity(&path)?;
        Some(Self { path, identity })
    }

    #[cfg(not(unix))]
    pub(crate) fn capture(_: &BoundListener) -> Option<Self> { None }
}

#[cfg(unix)]
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if socket_identity(&self.path) == Some(self.identity) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Run the accept loop for one listener on the current thread (module docs). Returns when the
/// server is stopping.
pub fn accept_loop(shared: Arc<Shared>, listener: BoundListener) -> Result<()> {
    let cleanup = SocketCleanup::capture(&listener);
    accept_with_cleanup(shared, listener, cleanup)
}

const ACCEPT_POLL_MS: i32 = 50;

#[cfg(unix)]
fn wait_readable(fd: std::os::unix::io::RawFd, timeout_ms: i32) {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a single initialized stack `pollfd` valid for the duration of `poll`.
    unsafe {
        let _ = libc::poll(&raw mut pfd, 1, timeout_ms);
    }
}

#[cfg(not(unix))]
fn wait_readable_fallback() {
    thread::sleep(Duration::from_millis(1));
}

pub(crate) fn accept_with_cleanup(
    shared: Arc<Shared>,
    listener: BoundListener,
    _cleanup: Option<SocketCleanup>,
) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::io::AsRawFd;

    while !shared.is_stopping() {
        let accepted = if let Some((tcp, _)) = listener.tcp.as_ref() {
            match tcp.accept() {
                Ok((stream, _)) => Some(crate::transport::Stream::Tcp(stream)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    #[cfg(unix)]
                    wait_readable(tcp.as_raw_fd(), ACCEPT_POLL_MS);
                    #[cfg(not(unix))]
                    wait_readable_fallback();
                    None
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => None,
                Err(_) => { thread::sleep(Duration::from_millis(100)); None }
            }
        } else {
            #[cfg(unix)]
            {
                match listener.unix.as_ref().map(|(sock, _)| sock.accept()) {
                    Some(Ok((stream, _))) => Some(crate::transport::Stream::Unix(stream)),
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if let Some((sock, _)) = listener.unix.as_ref() {
                            wait_readable(sock.as_raw_fd(), ACCEPT_POLL_MS);
                        }
                        None
                    }
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => None,
                    Some(Err(_)) => { thread::sleep(Duration::from_millis(100)); None }
                    None => None,
                }
            }
            #[cfg(not(unix))]
            { None }
        };
        let Some(stream) = accepted else { continue };
        let nonblocking_result = match &stream {
            #[cfg(test)]
            crate::transport::Stream::Memory { .. } => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "scripted streams cannot be accepted by a listener")),
            crate::transport::Stream::Tcp(s) | crate::transport::Stream::Tls { socket: s, .. } => s.set_nonblocking(false),
            crate::transport::Stream::TlsClient(_) => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "client TLS streams cannot be accepted by a listener")),
            #[cfg(unix)]
            crate::transport::Stream::Unix(s) => s.set_nonblocking(false),
        };
        if nonblocking_result.is_err() || stream.set_nodelay(shared.config.tcp_nodelay).is_err() {
            continue;
        }
        if let crate::transport::Stream::Tcp(ref tcp) = stream {
            let keepalive = crate::tcp_keepalive::TcpKeepaliveConfig::resolve(
                &shared.config.tcp_keepalive,
                |name| shared.server_setting(name),
            );
            let _ = keepalive.apply_to_stream(tcp);
        }
        let Some(permit) = shared.threads.try_acquire() else { continue };
        let id = shared.next_conn_id();
        let worker_shared = Arc::clone(&shared);
        let _ = thread::Builder::new().name(format!("pgarbor-conn-{id}"))
            .spawn(move || crate::connection::serve_connection_with_id(worker_shared, stream, permit, id));
    }
    Ok(())
}

fn io_error(message: String) -> PgError { PgError::new(SqlState::IO_ERROR, message) }

/// Maximum byte length of a NUL-terminated Unix-domain socket path (`sizeof(sun_path) - 1`).
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
const UNIX_PATH_MAX: usize = 103;
#[cfg(all(unix, not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))))]
const UNIX_PATH_MAX: usize = 107;

#[cfg(unix)]
fn bind_unix(dir: &std::path::Path, port: u16, mode: u32, spec: &ListenAddr) -> Result<BoundListener> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    let path = dir.join(format!(".s.PGSQL.{port}"));
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().as_bytes().len() > UNIX_PATH_MAX {
        return Err(io_error(format!("Unix-domain socket path \"{}\" is too long (maximum {UNIX_PATH_MAX} bytes)", path.display())));
    }
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let inspect = || std::fs::symlink_metadata(&path);
    let inspect_error = |e| io_error(format!("could not inspect {}: {e}", path.display()));
    match inspect() {
        Ok(original) => {
            if !original.file_type().is_socket() {
                return Err(io_error(format!("could not bind {}: path is not a socket", path.display())));
            }
            match UnixStream::connect(&path) {
                Ok(_) => return Err(io_error(format!("could not bind {}: address in use", path.display()))),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Err(e) => return Err(inspect_error(e)),
            }
            // A failed probe does not authorize removing a replacement entry.
            let current = inspect().map_err(inspect_error)?;
            if !current.file_type().is_socket() || current.dev() != original.dev() || current.ino() != original.ino() {
                return Err(io_error(format!("could not bind {}: socket changed during probe", path.display())));
            }
            std::fs::remove_file(&path).map_err(|e| io_error(format!("could not remove stale socket {}: {e}", path.display())))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(inspect_error(e)),
    }
    let listener = UnixListener::bind(&path).map_err(|e| io_error(format!("could not bind {}: {e}", path.display())))?;
    let setup = (|| -> std::io::Result<()> {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        listener.set_nonblocking(true)
    })();
    if let Err(e) = setup {
        drop(listener);
        let _ = std::fs::remove_file(&path);
        return Err(io_error(format!("could not configure {}: {e}", path.display())));
    }
    Ok(BoundListener { tcp: None, unix: Some((listener, path)), spec: spec.clone() })
}

#[cfg(not(unix))]
fn bind_unix(_dir: &std::path::Path, _port: u16, _mode: u32, _spec: &ListenAddr) -> Result<BoundListener> {
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "Unix-domain sockets are not supported on this platform"))
}

fn cleanup_unix_files<'a>(listeners: impl Iterator<Item = &'a BoundListener>) {
    #[cfg(unix)]
    for listener in listeners {
        if let Some((_, path)) = listener.unix.as_ref() { let _ = std::fs::remove_file(path); }
    }
    #[cfg(not(unix))]
    let _ = listeners;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_tcp_ports_are_resolved_and_distinct() {
        let cfg = ServerConfig::loopback("main").with_tcp("127.0.0.1", 0);
        let a = bind_all(&cfg).expect("first ephemeral bind");
        let b = bind_all(&cfg).expect("second ephemeral bind");
        let port_a = a[0].tcp_addr().map(|a| a.port());
        let port_b = b[0].tcp_addr().map(|a| a.port());
        assert!(port_a.is_some() && port_b.is_some() && port_a != port_b);
    }

    #[test]
    fn occupied_tcp_port_reports_address_in_use() {
        let socket = TcpListener::bind(("127.0.0.1", 0)).expect("reserve local port");
        let port = socket.local_addr().expect("reserved address").port();
        let cfg = ServerConfig::loopback("main").with_tcp("127.0.0.1", port);
        let error = bind_all(&cfg).err().expect("occupied port must fail");
        assert!(error.message.contains("address in use"));
    }

    #[test]
    fn branch_port_allocator_assigns_stable_ports_and_exhausts_cleanly() {
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("probe");
        let p = probe.local_addr().expect("addr").port();
        drop(probe);
        let alloc = BranchPortAllocator::new(p, p).expect("range");
        let (l1, a1) = alloc.allocate_and_bind("branch-a", "127.0.0.1").expect("bind a");
        assert_eq!(a1.port(), p);
        assert_eq!(alloc.port_for("branch-a"), Some(p));
        let err = alloc.allocate_and_bind("branch-b", "127.0.0.1").expect_err("exhausted");
        assert_eq!(err.sqlstate.code(), "53400");
        drop(l1);
        let (_l2, a2) = alloc.allocate_and_bind("branch-a", "127.0.0.1").expect("rebind a");
        assert_eq!(a2.port(), p);
    }

    #[cfg(unix)]
    #[test]
    fn unix_port_zero_uses_first_tcp_port_even_when_listed_first() {
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let mut cfg = ServerConfig::loopback("main").with_unix(fixture.path(), 0);
        cfg.listen.swap(0, 1);
        cfg.listen.push(cfg.listen[1].clone());

        let listeners = bind_all(&cfg).expect("bind all listeners");
        let port = listeners[1].tcp_addr().expect("first TCP listener").port();
        assert_ne!(port, listeners[2].tcp_addr().expect("second TCP listener").port());
        assert_eq!(
            listeners[0].unix_path(),
            Some(fixture.path().join(format!(".s.PGSQL.{port}")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_multi_listener_bind_removes_socket_created_by_this_attempt() {
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let cfg = ServerConfig::loopback("main")
            .with_unix(fixture.path(), 65431)
            .with_unix(fixture.path(), 65431);
        let error = bind_all(&cfg).err().expect("duplicate bind must fail");
        assert!(error.message.contains("address in use"));
        assert!(!fixture.path().join(".s.PGSQL.65431").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unix_path_limit_is_reported_before_bind() {
        use std::os::unix::ffi::OsStrExt;
        let suffix_len = "/.s.PGSQL.5432".len();
        let dir = PathBuf::from(format!("/{}", "x".repeat(UNIX_PATH_MAX - suffix_len)));
        assert_eq!(dir.join(".s.PGSQL.5432").as_os_str().as_bytes().len(), UNIX_PATH_MAX + 1);
        let cfg = ServerConfig::loopback("main").with_unix(dir, 5432);
        let error = bind_all(&cfg).err().expect("long Unix path must fail");
        assert_eq!(error.sqlstate.code(), "58030");
        assert!(error.message.contains(&format!("maximum {UNIX_PATH_MAX} bytes")));
    }

    #[cfg(unix)]
    #[test]
    fn unix_bind_preserves_non_socket_paths() {
        use std::os::unix::fs::symlink;
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let dir = fixture.path();
        let cfg = ServerConfig::loopback("main").with_unix(dir, 65431);
        let path = dir.join(".s.PGSQL.65431");
        std::fs::write(&path, b"keep").expect("create ordinary file");
        let err = bind_all(&cfg).err().expect("file must block bind");
        assert_eq!(err.sqlstate.code(), "58030");
        assert_eq!(std::fs::read(&path).expect("original file"), b"keep");
        std::fs::remove_file(&path).expect("clear fixture");
        symlink("missing", &path).expect("create dangling link");
        let err = bind_all(&cfg).err().expect("link must block bind");
        assert_eq!(err.sqlstate.code(), "58030");
        assert_eq!(std::fs::read_link(&path).expect("original link"), PathBuf::from("missing"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_bind_preserves_active_socket_and_links_to_stale_sockets() {
        use std::os::unix::net::UnixListener;
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let dir = fixture.path();
        let cfg = ServerConfig::loopback("main").with_unix(dir, 65431);
        let path = dir.join(".s.PGSQL.65431");
        let live = UnixListener::bind(&path).expect("bind live socket");
        let err = bind_all(&cfg).err().expect("active socket must block bind");
        assert!(err.message.contains("address in use"));
        drop(live);
        let old = dir.join("old");
        std::fs::rename(&path, &old).expect("move stale socket");
        std::os::unix::fs::symlink(&old, &path).expect("link stale socket");
        let err = bind_all(&cfg).err().expect("link must block bind");
        assert_eq!(err.sqlstate.code(), "58030");
        assert_eq!(std::fs::read_link(&path).expect("preserved link"), old);
    }

    #[cfg(unix)]
    #[test]
    fn stale_unix_socket_is_removed_before_binding() {
        use std::os::unix::net::UnixListener;
        // Keep the socket name short even when TMPDIR is long on macOS.
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let dir = fixture.path();
        let path = dir.join(".s.PGSQL.65431");
        let stale = UnixListener::bind(&path).expect("create stale socket");
        drop(stale);
        let cfg = ServerConfig::loopback("main").with_unix(dir, 65431);
        let listeners = bind_all(&cfg).expect("stale socket is replaced");
        assert!(path.exists());
        drop(listeners);
    }

    #[cfg(unix)]
    #[test]
    fn tcp_accept_wakes_promptly_and_stops_within_poll_timeout() {
        let db = pgarbor::Database::in_memory().expect("database");
        let cfg = ServerConfig::loopback("main").with_tcp("127.0.0.1", 0);
        let listeners = bind_all(&cfg).expect("bind");
        let addr = listeners[0].tcp_addr().expect("tcp addr");
        let listener = listeners.into_iter().next().expect("listener");
        let shared = Shared::new(db, cfg);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || accept_loop(shared_bg, listener));
        // Let the accept loop enter `poll()`.
        thread::sleep(Duration::from_millis(15));
        let start = std::time::Instant::now();
        let mut client = std::net::TcpStream::connect(addr).expect("connect");
        use std::io::Write;
        // Send Terminate ('X', len=4) so serve_connection finishes quickly.
        client.write_all(&[b'X', 0, 0, 0, 4]).expect("write");
        drop(client);
        let connect_ms = start.elapsed().as_millis();
        assert!(connect_ms < 25, "expected prompt poll wake, connect took {connect_ms}ms");
        let stop_start = std::time::Instant::now();
        shared.request_stop();
        handle.join().expect("join").expect("accept_loop ok");
        let stop_ms = stop_start.elapsed().as_millis();
        assert!(stop_ms <= 200, "expected shutdown <= 200ms, got {stop_ms}ms");
    }

    #[cfg(unix)]
    #[test]
    fn unix_accept_wakes_promptly() {
        let fixture = tempfile::tempdir_in("/tmp").expect("create socket fixture");
        let db = pgarbor::Database::in_memory().expect("database");
        let cfg = ServerConfig::loopback("main").with_unix(fixture.path(), 65432);
        let listeners = bind_all(&cfg).expect("bind");
        let listener = listeners.into_iter().find(|l| l.unix_path().is_some()).expect("unix listener");
        let path = listener.unix_path().expect("unix path");
        let shared = Shared::new(db, cfg);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || accept_loop(shared_bg, listener));
        thread::sleep(Duration::from_millis(15));
        let start = std::time::Instant::now();
        let mut client = std::os::unix::net::UnixStream::connect(&path).expect("unix connect");
        use std::io::Write;
        client.write_all(&[b'X', 0, 0, 0, 4]).expect("write");
        drop(client);
        assert!(start.elapsed() < Duration::from_millis(25), "unix connect waited too long");
        shared.request_stop();
        handle.join().expect("join").expect("accept_loop ok");
    }
}
