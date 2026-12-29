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
                    other => {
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::thread;

        use crate::ext_host::magic::PgMagicStruct;
        use crate::ext_host::protocol::{MagicInfo, DEFAULT_MAX_FRAME_BYTES};

        #[test]
        fn recursive_call_spi_call_value_and_lifecycle() -> Result<()> {
            let (mut client, mut worker) =
                HostClient::connect_pair(DEFAULT_MAX_FRAME_BYTES, HookRegistry::fail_closed_default())?;
            let handle = thread::spawn(move || -> Result<()> {
                // 1. Load
                let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                let HostRequest::Load { frame_id, path, .. } = req else {
                    return Err(PgError::internal("expected Load"));
                };
                write_frame(
                    &mut worker,
                    &HostReply::Loaded {
                        frame_id,
                        library: path,
                        magic: MagicInfo::from_magic(&PgMagicStruct::expected()),
                        hooks: HookSnapshot::default(),
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )?;

                // 2. Outer Call
                let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                let HostRequest::Call { frame_id: outer_id, .. } = req else {
                    return Err(PgError::internal("expected outer Call"));
                };
                write_frame(
                    &mut worker,
                    &HostReply::Notice {
                        frame_id: outer_id,
                        sqlstate: "00000".to_string(),
                        message: "starting outer".to_string(),
                        detail: None,
                        hint: None,
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )?;
                write_frame(
                    &mut worker,
                    &HostReply::SpiExecute {
                        frame_id: outer_id,
                        call_id: 10,
                        sql: "SELECT inner_fn()".to_string(),
                        read_only: true,
                        count: 1,
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )?;

                // 3. Re-entrant inner Call while outer SPI is active
                let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                let HostRequest::Call {
                    frame_id: inner_id,
                    symbol,
                    args,
                    ..
                } = req
                else {
                    return Err(PgError::internal("expected inner Call"));
                };
                assert_eq!(symbol, "inner_fn");
                let inner_val = args
                    .first()
                    .and_then(|v| v.as_deref())
                    .unwrap_or("0")
                    .to_string();
                write_frame(
                    &mut worker,
                    &HostReply::Value {
                        frame_id: inner_id,
                        value: Some(format!("inner:{inner_val}")),
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )?;

                // 4. Receive SPI result and finish outer Call
                let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                let HostRequest::Call {
                    frame_id: spi_ack_id,
                    library,
                    args: spi_args,
                    fn_id,
                    ..
                } = req
                else {
                    return Err(PgError::internal("expected SPI result"));
                };
                assert_eq!(spi_ack_id, outer_id);
                assert_eq!(library, "$spi");
                assert_eq!(fn_id, 10);
                let spi_val = spi_args.first().and_then(|v| v.as_deref()).unwrap_or("");
                write_frame(
                    &mut worker,
                    &HostReply::Value {
                        frame_id: outer_id,
                        value: Some(format!("outer({spi_val})")),
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )?;

                // 5. SetGuc / Invalidate / Shutdown
                for _ in 0..3 {
                    let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                    write_frame(
                        &mut worker,
                        &HostReply::Value {
                            frame_id: req.frame_id(),
                            value: None,
                        },
                        DEFAULT_MAX_FRAME_BYTES,
                    )?;
                }
                Ok(())
            });

            client.load("$libdir/mock.so", "/mock/lib")?;
            let mut notices = Vec::new();
            let result = client.call_with_spi(
                "$libdir/mock.so",
                "outer_fn",
                vec![Some("42".to_string())],
                1,
                &mut |cli, call_id, sql, read_only, count| {
                    assert_eq!(call_id, 10);
                    assert_eq!(sql, "SELECT inner_fn()");
                    assert!(read_only);
                    assert_eq!(count, 1);
                    let mut inner_notices = Vec::new();
                    cli.call_with_spi(
                        "$libdir/mock.so",
                        "inner_fn",
                        vec![Some("7".to_string())],
                        2,
                        &mut |_c, _id, _s, _ro, _n| Err(PgError::internal("unexpected nested SPI")),
                        &mut |st, msg, _, _| inner_notices.push((st.to_string(), msg.to_string())),
                    )
                },
                &mut |st, msg, _, _| notices.push((st.to_string(), msg.to_string())),
            )?;
            assert_eq!(result.as_deref(), Some("outer(inner:7)"));
            assert_eq!(notices, vec![("00000".to_string(), "starting outer".to_string())]);
            client.set_guc("work_mem", "16MB", false)?;
            client.invalidate("pg_proc", vec![12345])?;
            client.shutdown()?;
            handle
                .join()
                .map_err(|_| PgError::internal("loopback worker panicked"))??;
            Ok(())
        }

        #[test]
        fn load_rejects_hook_diff_fail_closed() -> Result<()> {
            let (mut client, mut worker) =
                HostClient::connect_pair(DEFAULT_MAX_FRAME_BYTES, HookRegistry::fail_closed_default())?;
            let handle = thread::spawn(move || -> Result<()> {
                let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
                let mut hooks = HookSnapshot::default();
                hooks.hooks.insert("planner_hook".to_string(), 0xdead_beef);
                write_frame(
                    &mut worker,
                    &HostReply::Loaded {
                        frame_id: req.frame_id(),
                        library: "badhook.so".to_string(),
                        magic: MagicInfo::from_magic(&PgMagicStruct::expected()),
                        hooks,
                    },
                    DEFAULT_MAX_FRAME_BYTES,
                )
            });

            let Err(err) = client.load("badhook.so", "/mock/lib") else {
                return Err(PgError::internal("expected fail-closed 0A000"));
            };
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
            assert!(err.message.contains("planner_hook"));
            // Poisoned client must reject subsequent operations without talking to the worker.
            assert!(client.load("other.so", "/mock/lib").is_err());
            assert!(client.set_guc("work_mem", "16MB", false).is_err());
            handle
                .join()
                .map_err(|_| PgError::internal("loopback worker panicked"))??;
            Ok(())
        }

        #[test]
        fn spawned_c_host_e2e_sample_bad_magic_and_hook() -> Result<()> {
            use crate::ext_host::loader::platform_dlsuffix;

            let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let host_src_dir = workspace_root.join("tools/pgarbor-pg-host");
            let build_dir = tempfile::Builder::new()
                .prefix("pgh-build-")
                .tempdir()
                .map_err(|e| PgError::internal(format!("failed to create build tempdir: {e}")))?;

            let make_status = Command::new("make")
                .arg("-C")
                .arg(&host_src_dir)
                .arg(format!("BUILD_DIR={}", build_dir.path().display()))
                .status()
                .map_err(|e| PgError::internal(format!("failed to run make: {e}")))?;
            assert!(make_status.success(), "make failed with status {make_status}");

            let dlsuffix = platform_dlsuffix();
            let host_bin = build_dir.path().join("pgarbor-pg-host");
            let sample_ext = build_dir.path().join(format!("sample_ext{dlsuffix}"));
            let bad_magic_ext = build_dir.path().join(format!("bad_magic_ext{dlsuffix}"));
            let hook_ext = build_dir.path().join(format!("hook_ext{dlsuffix}"));
            let libdir = build_dir.path().to_string_lossy().to_string();

            let mut host = HostClient::spawn(
                &host_bin,
                DEFAULT_MAX_FRAME_BYTES,
                HookRegistry::fail_closed_default(),
            )?;

            // 1. Load sample_ext succeeds & passes PG 18.7 magic + hook checks.
            let sample_path = sample_ext.to_string_lossy().to_string();
            host.client_mut().load(&sample_path, &libdir)?;

            // 2. add_ints(["19", "23"]) -> Some("42").
            let sum = host.client_mut().call_with_spi(
                &sample_path,
                "add_ints",
                vec![Some("19".to_string()), Some("23".to_string())],
                1,
                &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
                &mut |_st, _msg, _d, _h| {},
            )?;
            assert_eq!(sum.as_deref(), Some("42"));

            // 3. echo_upper(["pgarbor"]) -> Some("PGARBOR").
            let upper = host.client_mut().call_with_spi(
                &sample_path,
                "echo_upper",
                vec![Some("pgarbor".to_string())],
                2,
                &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
                &mut |_st, _msg, _d, _h| {},
            )?;
            assert_eq!(upper.as_deref(), Some("PGARBOR"));

            // 4. spi_eval(["SELECT 6 * 7"]) round-trips through call_with_spi -> Some("42").
            let mut seen_sql = Vec::new();
            let spi_res = host.client_mut().call_with_spi(
                &sample_path,
                "spi_eval",
                vec![Some("SELECT 6 * 7".to_string())],
                3,
                &mut |_c, call_id, sql, read_only, count| {
                    assert_eq!(call_id, 1);
                    assert!(read_only);
                    assert_eq!(count, 1);
                    seen_sql.push(sql.to_string());
                    Ok(Some("42".to_string()))
                },
                &mut |_st, _msg, _d, _h| {},
            )?;
            assert_eq!(seen_sql, vec!["SELECT 6 * 7".to_string()]);
            assert_eq!(spi_res.as_deref(), Some("42"));

            // 5. bad_magic_ext fails with PG version mismatch (XX000) before _PG_init.
            let bad_magic_path = bad_magic_ext.to_string_lossy().to_string();
            let Err(bad_err) = host.load(&bad_magic_path, &libdir) else {
                return Err(PgError::internal("expected PG version mismatch error"));
            };
            assert_eq!(bad_err.sqlstate, SqlState::INTERNAL_ERROR);
            assert!(
                bad_err.message.contains("version mismatch"),
                "unexpected message: {}",
                bad_err.message
            );
            assert_eq!(
                bad_err.detail.as_deref(),
                Some("Server is version 18, library is version 17.")
            );

            // 6. hook_ext fails closed with 0A000 (EXT-HOOK) and recycles the worker cleanly.
            let hook_path = hook_ext.to_string_lossy().to_string();
            let Err(hook_err) = host.load(&hook_path, &libdir) else {
                return Err(PgError::internal("expected fail-closed EXT-HOOK error"));
            };
            assert_eq!(hook_err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
            assert!(
                hook_err.message.contains("planner_hook"),
                "unexpected message: {}",
                hook_err.message
            );

            // 7. Recycled worker is clean and can load/call sample_ext again without hook poisoning.
            host.load(&sample_path, &libdir)?;
            let sum2 = host.client_mut().call_with_spi(
                &sample_path,
                "add_ints",
                vec![Some("10".to_string()), Some("32".to_string())],
                4,
                &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
                &mut |_st, _msg, _d, _h| {},
            )?;
            assert_eq!(sum2.as_deref(), Some("42"));

            // 8. shutdown() exits cleanly with status 0.
            let status = host.shutdown()?;
            assert!(status.success(), "host exited with non-zero status: {status}");
            assert_eq!(status.code(), Some(0));

            // Temp build dir is removed cleanly when `build_dir` drops.
            drop(build_dir);
            Ok(())
        }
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
