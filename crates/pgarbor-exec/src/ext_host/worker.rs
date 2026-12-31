//! Pure-sync extension host session client over Unix `socketpair` (RFC 003 §3).
//!
//! Non-Unix / WASM targets compile cleanly with zero warnings and return `0A000`.

#[cfg(unix)]
mod unix {
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use pgarbor_common::{PgError, Result, SqlState};

    use crate::ext_host::magic::validate_magic;
    use crate::ext_host::protocol::{
        read_frame, write_frame, HookRegistry, HookSnapshot, HostReply, HostRequest,
    };

    const SPAWN_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
    const SPAWN_POLL_INTERVAL: Duration = Duration::from_millis(10);

    /// Spawned out-of-process `pgarbor-pg-host` child paired with its [`HostClient`].
    ///
    /// Dropping without calling [`Self::shutdown`] kills and reaps the child process.
    pub struct SpawnedHost {
        client: HostClient<UnixStream>,
        child: Option<Child>,
        host_bin: PathBuf,
        max_frame_bytes: usize,
        initial_hooks: HookRegistry,
    }

    impl SpawnedHost {
        pub fn client_mut(&mut self) -> &mut HostClient<UnixStream> {
            &mut self.client
        }

        /// Load an extension library. On any rejection or error, kill the potentially poisoned
        /// host worker and recycle a fresh clean worker before returning the original error.
        pub fn load(&mut self, path: &str, libdir: &str) -> Result<HookSnapshot> {
            match self.client.load(path, libdir) {
                Ok(hooks) => Ok(hooks),
                Err(err) => {
                    self.recycle();
                    Err(err)
                }
            }
        }

        fn kill_child(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        fn recycle(&mut self) {
            self.kill_child();
            match spawn_host_process(&self.host_bin) {
                Ok((stream, child)) => {
                    self.client = HostClient::new(stream, self.max_frame_bytes, self.initial_hooks.clone());
                    self.child = Some(child);
                }
                Err(_) => {
                    self.client.poisoned = true;
                }
            }
        }

        pub fn set_guc(&mut self, name: &str, value: &str, is_superuser: bool) -> Result<()> {
            self.client.set_guc(name, value, is_superuser)
        }

        /// Gracefully send `shutdown`, wait for the ack, and reap the host process.
        pub fn shutdown(mut self) -> Result<ExitStatus> {
            self.client.shutdown()?;
            let Some(mut child) = self.child.take() else {
                return Err(PgError::internal("extension host child handle missing"));
            };
            child.wait().map_err(|e| {
                PgError::internal(format!("failed to wait on extension host process: {e}"))
            })
        }
    }

    impl Drop for SpawnedHost {
        fn drop(&mut self) {
            self.kill_child();
        }
    }

    fn spawn_host_process(host_bin: &Path) -> Result<(UnixStream, Child)> {
        let dir = tempfile::Builder::new()
            .prefix("pgh-")
            .tempdir()
            .map_err(|e| {
                PgError::internal(format!("failed to create extension host temp dir: {e}"))
            })?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).map_err(
            |e| PgError::internal(format!("failed to chmod extension host temp dir: {e}")),
        )?;
        let sock_path = dir.path().join("s");
        let listener = UnixListener::bind(&sock_path).map_err(|e| {
            PgError::internal(format!("failed to bind extension host socket: {e}"))
        })?;
        listener.set_nonblocking(true).map_err(|e| {
            PgError::internal(format!("failed to configure extension host listener: {e}"))
        })?;

        let mut child = Command::new(host_bin)
            .arg("--socket")
            .arg(&sock_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                PgError::internal(format!(
                    "failed to spawn extension host \"{}\": {e}",
                    host_bin.display()
                ))
            })?;

        let deadline = Instant::now() + SPAWN_ACCEPT_TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _addr)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if let Some(status) = child.try_wait().map_err(|err| {
                        PgError::internal(format!("failed to poll extension host child: {err}"))
                    })? {
                        let _ = std::fs::remove_file(&sock_path);
                        return Err(PgError::internal(format!(
                            "extension host exited before connecting (status {status})"
                        )));
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = std::fs::remove_file(&sock_path);
                        return Err(PgError::internal(
                            "timed out waiting for extension host to connect",
                        ));
                    }
                    std::thread::sleep(SPAWN_POLL_INTERVAL);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&sock_path);
                    return Err(PgError::internal(format!(
                        "failed to accept extension host connection: {e}"
                    )));
                }
            }
        };

        // Unlink the socket path immediately; the connected stream remains valid.
        let _ = std::fs::remove_file(&sock_path);
        drop(listener);
        drop(dir);

        stream.set_nonblocking(false).map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            PgError::internal(format!("failed to set extension host stream blocking: {e}"))
        })?;

        Ok((stream, child))
    }

    /// Pure-sync client driving one out-of-process extension host over a bidirectional stream.
    pub struct HostClient<S = UnixStream> {
        stream: S,
        max_frame_bytes: usize,
        next_frame_id: u64,
        hooks: HookRegistry,
        poisoned: bool,
    }

    impl HostClient<UnixStream> {
        /// Create a connected Unix `socketpair` returning `(engine_client, peer_stream)`.
        pub fn connect_pair(
            max_frame_bytes: usize,
            hooks: HookRegistry,
        ) -> Result<(Self, UnixStream)> {
            let (client_end, worker_end) = UnixStream::pair().map_err(|e| {
                PgError::internal(format!("failed to create extension host socketpair: {e}"))
            })?;
            Ok((Self::new(client_end, max_frame_bytes, hooks), worker_end))
        }

        /// Bind a private (`0700`) Unix listener, spawn `host_bin --socket <sock>`, accept the
        /// connection with a timeout, immediately unlink the socket, and return [`SpawnedHost`].
        pub fn spawn(
            host_bin: &Path,
            max_frame_bytes: usize,
            hooks: HookRegistry,
        ) -> Result<SpawnedHost> {
            let initial_hooks = hooks.clone();
            let (stream, child) = spawn_host_process(host_bin)?;
            Ok(SpawnedHost {
                client: Self::new(stream, max_frame_bytes, hooks),
                child: Some(child),
                host_bin: host_bin.to_path_buf(),
                max_frame_bytes,
                initial_hooks,
            })
        }
    }

    impl<S: Read + Write> HostClient<S> {
        pub fn new(stream: S, max_frame_bytes: usize, hooks: HookRegistry) -> Self {
            Self {
                stream,
                max_frame_bytes,
                next_frame_id: 1,
                hooks,
                poisoned: false,
            }
        }

        pub fn hook_registry(&self) -> &HookRegistry {
            &self.hooks
        }

        fn ensure_alive(&self) -> Result<()> {
            if self.poisoned {
                return Err(PgError::internal(
                    "extension host worker is poisoned after a rejected load and must be restarted",
                ));
            }
            Ok(())
        }

        fn alloc_frame_id(&mut self) -> u64 {
            let id = self.next_frame_id;
            self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
            id
        }

        /// Send `Load`, verify the returned PG 18.7 magic block and fail-closed hook snapshot diff,
        /// and advance the hook baseline only if every check succeeds.
        pub fn load(&mut self, path: &str, libdir: &str) -> Result<HookSnapshot> {
            self.ensure_alive()?;
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Load { frame_id, path: path.to_string(), libdir: libdir.to_string() };
            write_frame(&mut self.stream, &req, self.max_frame_bytes)
                .inspect_err(|_| self.poisoned = true)?;
            let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)
                .inspect_err(|_| self.poisoned = true)?;
            match reply {
                HostReply::Loaded { frame_id: reply_id, library, magic, hooks } => {
                    let check = (|| {
                        check_frame_id(frame_id, reply_id)?;
                        let decoded_magic = magic.to_magic()?;
                        validate_magic(&library, Some(&decoded_magic))?;
                        self.hooks.check_diff(&library, &hooks)
                    })();
                    if let Err(err) = check {
                        // The rejected library may already be loaded or have mutated hooks.
                        self.poisoned = true;
                        return Err(err);
                    }
                    self.hooks.commit(hooks.clone());
                    Ok(hooks)
                }
                HostReply::Error { frame_id: reply_id, sqlstate, message, detail, hint } => {
                    self.poisoned = true;
                    check_frame_id(frame_id, reply_id)?;
                    Err(reply_to_pg_error(&sqlstate, message, detail, hint))
                }
                other => {
                    self.poisoned = true;
                    Err(unexpected_reply("Loaded", &other))
                }
            }
        }

        /// Invoke an extension function, servicing re-entrant `SpiExecute` and `Notice` messages
        /// recursively until the matching `Value` or `Error` arrives.
        pub fn call_with_spi<F, N>(
            &mut self,
            library: &str,
            symbol: &str,
            args: Vec<Option<String>>,
            fn_id: u64,
            on_spi: &mut F,
            on_notice: &mut N,
        ) -> Result<Option<String>>
        where
            F: FnMut(&mut Self, u64, &str, bool, u64) -> Result<Option<String>>,
            N: FnMut(&str, &str, Option<&str>, Option<&str>),
        {
            self.ensure_alive()?;
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Call {
                frame_id,
                library: library.to_string(),
                symbol: symbol.to_string(),
                args,
                fn_id,
            };
            write_frame(&mut self.stream, &req, self.max_frame_bytes)
                .inspect_err(|_| self.poisoned = true)?;
            loop {
                let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)
                    .inspect_err(|_| self.poisoned = true)?;
                match reply {
                    HostReply::Notice { frame_id: reply_id, sqlstate, message, detail, hint } => {
                        check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)?;
                        on_notice(&sqlstate, &message, detail.as_deref(), hint.as_deref());
                    }
                    HostReply::SpiExecute { frame_id: reply_id, call_id, sql, read_only, count } => {
                        check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)?;
                        let spi_outcome = on_spi(self, call_id, &sql, read_only, count);
                        let response = match spi_outcome {
                            Ok(val) => HostRequest::Call {
                                frame_id,
                                library: "$spi".to_string(),
                                symbol: "result".to_string(),
                                args: vec![val],
                                fn_id: call_id,
                            },
                            Err(err) => HostRequest::Call {
                                frame_id,
                                library: "$spi".to_string(),
                                symbol: "error".to_string(),
                                args: vec![Some(err.sqlstate.code().to_string()), Some(err.message.clone())],
                                fn_id: call_id,
                            },
                        };
                        write_frame(&mut self.stream, &response, self.max_frame_bytes)
                            .inspect_err(|_| self.poisoned = true)?;
                    }
                    HostReply::Value { frame_id: reply_id, value } => {
                        check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)?;
                        return Ok(value);
                    }
                    HostReply::Error { frame_id: reply_id, sqlstate, message, detail, hint } => {
                        check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)?;
                        return Err(reply_to_pg_error(&sqlstate, message, detail, hint));
                    }
                    other @ HostReply::Loaded { .. } => {
                        self.poisoned = true;
                        return Err(unexpected_reply("Value/Error/SpiExecute/Notice", &other));
                    }
                }
            }
        }

        pub fn set_guc(&mut self, name: &str, value: &str, is_superuser: bool) -> Result<()> {
            self.ensure_alive()?;
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::SetGuc { frame_id, name: name.to_string(), value: value.to_string(), is_superuser };
            self.send_ack(frame_id, &req)
        }

        pub fn invalidate(&mut self, catalog: &str, oids: Vec<u32>) -> Result<()> {
            self.ensure_alive()?;
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Invalidate {
                frame_id,
                catalog: catalog.to_string(),
                oids,
            };
            self.send_ack(frame_id, &req)
        }

        pub fn shutdown(&mut self) -> Result<()> {
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Shutdown { frame_id };
            self.send_ack(frame_id, &req)
        }

        fn send_ack(&mut self, frame_id: u64, req: &HostRequest) -> Result<()> {
            write_frame(&mut self.stream, req, self.max_frame_bytes)
                .inspect_err(|_| self.poisoned = true)?;
            let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)
                .inspect_err(|_| self.poisoned = true)?;
            match reply {
                HostReply::Value { frame_id: reply_id, .. } => {
                    check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)
                }
                HostReply::Error { frame_id: reply_id, sqlstate, message, detail, hint } => {
                    check_frame_id(frame_id, reply_id).inspect_err(|_| self.poisoned = true)?;
                    Err(reply_to_pg_error(&sqlstate, message, detail, hint))
                }
                other => {
                    self.poisoned = true;
                    Err(unexpected_reply("Value/Error", &other))
                }
            }
        }
    }

    fn check_frame_id(expected: u64, got: u64) -> Result<()> {
        if expected != got {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!("mismatched extension host frame_id: expected {expected}, got {got}"),
            ));
        }
        Ok(())
    }

    fn unexpected_reply(expected: &str, got: &HostReply) -> PgError {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("unexpected extension host reply (expected {expected}, got {got:?})"),
        )
    }

    fn reply_to_pg_error(
        sqlstate: &str,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
    ) -> PgError {
        let state = sqlstate
            .as_bytes()
            .try_into()
            .map(SqlState)
            .unwrap_or(SqlState::INTERNAL_ERROR);
        let mut err = PgError::new(state, message);
        if let Some(d) = detail {
            err = err.with_detail(d);
        }
        if let Some(h) = hint {
            err = err.with_hint(h);
        }
        err
    }

}

#[cfg(unix)]
pub use unix::{HostClient, SpawnedHost};

#[cfg(not(unix))]
mod non_unix {
    use std::path::Path;
    use std::process::ExitStatus;

    use pgarbor_common::{PgError, Result};

    use crate::ext_host::protocol::{HookRegistry, HookSnapshot};

    /// Non-Unix / WASM stub returning `0A000` (`FEATURE_NOT_SUPPORTED`).
    pub struct SpawnedHost {
        client: HostClient<()>,
    }

    impl SpawnedHost {
        pub fn client_mut(&mut self) -> &mut HostClient<()> {
            &mut self.client
        }

        pub fn set_guc(&mut self, _name: &str, _value: &str, _is_superuser: bool) -> Result<()> {
            Err(unsupported_host())
        }

        pub fn shutdown(self) -> Result<ExitStatus> {
            Err(unsupported_host())
        }
    }

    /// Non-Unix / WASM stub returning `0A000` (`FEATURE_NOT_SUPPORTED`).
    pub struct HostClient<S = ()> {
        _marker: std::marker::PhantomData<S>,
    }

    impl<S> HostClient<S> {
        pub fn connect_pair(_max_frame_bytes: usize, _hooks: HookRegistry) -> Result<(Self, ())> {
            Err(unsupported())
        }

        pub fn spawn(
            _host_bin: &Path,
            _max_frame_bytes: usize,
            _hooks: HookRegistry,
        ) -> Result<SpawnedHost> {
            Err(unsupported_host())
        }

        pub fn load(&mut self, _path: &str, _libdir: &str) -> Result<HookSnapshot> {
            Err(unsupported())
        }

        pub fn set_guc(&mut self, _name: &str, _value: &str, _is_superuser: bool) -> Result<()> {
            Err(unsupported())
        }

        pub fn invalidate(&mut self, _catalog: &str, _oids: Vec<u32>) -> Result<()> {
            Err(unsupported())
        }

        pub fn shutdown(&mut self) -> Result<()> {
            Err(unsupported())
        }
    }

    fn unsupported() -> PgError {
        PgError::unimplemented("EXT-01", "C extension host requires a Unix platform")
    }

    fn unsupported_host() -> PgError {
        PgError::unimplemented("EXT-HOST", "C extension host requires a Unix platform")
    }
}

#[cfg(not(unix))]
pub use non_unix::{HostClient, SpawnedHost};

#[cfg(all(unix, test))]
#[path = "worker_tests.rs"]
mod tests;
