//! Pure-sync extension host session client over Unix `socketpair` (RFC 003 §3).
//!
//! Non-Unix / WASM targets compile cleanly with zero warnings and return `0A000`.

#[cfg(unix)]
mod unix {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use pgarbor_common::{PgError, Result, SqlState};

    use crate::ext_host::magic::validate_magic;
    use crate::ext_host::protocol::{
        read_frame, write_frame, HookRegistry, HookSnapshot, HostReply, HostRequest,
    };

    /// Pure-sync client driving one out-of-process extension host over a bidirectional stream.
    pub struct HostClient<S = UnixStream> {
        stream: S,
        max_frame_bytes: usize,
        next_frame_id: u64,
        hooks: HookRegistry,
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
    }

    impl<S: Read + Write> HostClient<S> {
        pub fn new(stream: S, max_frame_bytes: usize, hooks: HookRegistry) -> Self {
            Self {
                stream,
                max_frame_bytes,
                next_frame_id: 1,
                hooks,
            }
        }

        pub fn hook_registry(&self) -> &HookRegistry {
            &self.hooks
        }

        fn alloc_frame_id(&mut self) -> u64 {
            let id = self.next_frame_id;
            self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
            id
        }

        /// Send `Load`, verify the returned PG 18.7 magic block and fail-closed hook snapshot diff,
        /// and advance the hook baseline only if every check succeeds.
        pub fn load(&mut self, path: &str, libdir: &str) -> Result<HookSnapshot> {
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Load {
                frame_id,
                path: path.to_string(),
                libdir: libdir.to_string(),
            };
            write_frame(&mut self.stream, &req, self.max_frame_bytes)?;
            let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)?;
            match reply {
                HostReply::Loaded {
                    frame_id: reply_id,
                    library,
                    magic,
                    hooks,
                } => {
                    check_frame_id(frame_id, reply_id)?;
                    let decoded_magic = magic.to_magic()?;
                    validate_magic(&library, Some(&decoded_magic))?;
                    self.hooks.check_diff(&library, &hooks)?;
                    self.hooks.commit(hooks.clone());
                    Ok(hooks)
                }
                HostReply::Error {
                    frame_id: reply_id,
                    sqlstate,
                    message,
                    detail,
                    hint,
                } => {
                    check_frame_id(frame_id, reply_id)?;
                    Err(reply_to_pg_error(&sqlstate, message, detail, hint))
                }
                other => Err(unexpected_reply("Loaded", &other)),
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
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::Call {
                frame_id,
                library: library.to_string(),
                symbol: symbol.to_string(),
                args,
                fn_id,
            };
            write_frame(&mut self.stream, &req, self.max_frame_bytes)?;
            loop {
                let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)?;
                match reply {
                    HostReply::Notice {
                        frame_id: reply_id,
                        sqlstate,
                        message,
                        detail,
                        hint,
                    } => {
                        check_frame_id(frame_id, reply_id)?;
                        on_notice(&sqlstate, &message, detail.as_deref(), hint.as_deref());
                    }
                    HostReply::SpiExecute {
                        frame_id: reply_id,
                        call_id,
                        sql,
                        read_only,
                        count,
                    } => {
                        check_frame_id(frame_id, reply_id)?;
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
                        write_frame(&mut self.stream, &response, self.max_frame_bytes)?;
                    }
                    HostReply::Value {
                        frame_id: reply_id,
                        value,
                    } => {
                        check_frame_id(frame_id, reply_id)?;
                        return Ok(value);
                    }
                    HostReply::Error {
                        frame_id: reply_id,
                        sqlstate,
                        message,
                        detail,
                        hint,
                    } => {
                        check_frame_id(frame_id, reply_id)?;
                        return Err(reply_to_pg_error(&sqlstate, message, detail, hint));
                    }
                    other => return Err(unexpected_reply("Value/Error/SpiExecute/Notice", &other)),
                }
            }
        }

        pub fn set_guc(&mut self, name: &str, value: &str) -> Result<()> {
            let frame_id = self.alloc_frame_id();
            let req = HostRequest::SetGuc {
                frame_id,
                name: name.to_string(),
                value: value.to_string(),
            };
            self.send_ack(frame_id, &req)
        }

        pub fn invalidate(&mut self, catalog: &str, oids: Vec<u32>) -> Result<()> {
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
            write_frame(&mut self.stream, req, self.max_frame_bytes)?;
            let reply: HostReply = read_frame(&mut self.stream, self.max_frame_bytes)?;
            match reply {
                HostReply::Value {
                    frame_id: reply_id, ..
                } => check_frame_id(frame_id, reply_id),
                HostReply::Error {
                    frame_id: reply_id,
                    sqlstate,
                    message,
                    detail,
                    hint,
                } => {
                    check_frame_id(frame_id, reply_id)?;
                    Err(reply_to_pg_error(&sqlstate, message, detail, hint))
                }
                other => Err(unexpected_reply("Value/Error", &other)),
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
            client.set_guc("work_mem", "16MB")?;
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
            handle
                .join()
                .map_err(|_| PgError::internal("loopback worker panicked"))??;
            Ok(())
        }
    }
}

#[cfg(unix)]
pub use unix::HostClient;

#[cfg(not(unix))]
mod non_unix {
    use pgarbor_common::{PgError, Result};

    use crate::ext_host::protocol::{HookRegistry, HookSnapshot};

    /// Non-Unix / WASM stub returning `0A000` (`FEATURE_NOT_SUPPORTED`).
    pub struct HostClient<S = ()> {
        _marker: std::marker::PhantomData<S>,
    }

    impl<S> HostClient<S> {
        pub fn connect_pair(_max_frame_bytes: usize, _hooks: HookRegistry) -> Result<(Self, ())> {
            Err(unsupported())
        }

        pub fn load(&mut self, _path: &str, _libdir: &str) -> Result<HookSnapshot> {
            Err(unsupported())
        }

        pub fn set_guc(&mut self, _name: &str, _value: &str) -> Result<()> {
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
}

#[cfg(not(unix))]
pub use non_unix::HostClient;
