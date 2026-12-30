// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;

#[test]
fn duration_values() {
    for (input, expected) in [("0", 0), ("5000", 5000), ("5s", 5000), ("1min", 60_000),
        ("250ms", 250), ("1h", 3_600_000), ("1d", 86_400_000), ("garbage", 0)] {
        assert_eq!(parse_pg_duration_ms(input).ok(), Some(expected));
    }
}

#[test]
fn dispatch_table_and_skip_until_sync() {
    let cases = [
        (Frontend::Query(String::new()), Action::Query),
        (Frontend::Parse { name: String::new(), query: String::new(), param_oids: vec![] }, Action::Extended),
        (Frontend::Bind { portal: String::new(), statement: String::new(), param_formats: vec![], params: vec![], result_formats: vec![] }, Action::Extended),
        (Frontend::Execute { portal: String::new(), max_rows: 0 }, Action::Extended),
        (Frontend::Describe { kind: crate::frontend::TargetKind::Statement, name: String::new() }, Action::Extended),
        (Frontend::Close { kind: crate::frontend::TargetKind::Portal, name: String::new() }, Action::Extended),
        (Frontend::Sync, Action::Sync), (Frontend::Flush, Action::Extended),
        (Frontend::Terminate, Action::Terminate), (Frontend::CopyData(vec![]), Action::Ignore),
        (Frontend::CopyDone, Action::Ignore), (Frontend::CopyFail(String::new()), Action::Ignore),
        (Frontend::FunctionCall(vec![]), Action::FunctionCall), (Frontend::Password(vec![]), Action::Password),
    ];
    for (msg, expected) in cases {
        assert_eq!(classify(&msg, false), expected);
        let skip_expected = match expected {
            Action::Sync => Action::Sync,
            Action::Terminate => Action::Terminate,
            _ => Action::Ignore,
        };
        assert_eq!(classify(&msg, true), skip_expected);
    }
}

#[test]
fn pipelined_parse_bind_execute_sync_flushes_once_at_sync() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    fn push_frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
        buf.push(tag);
        buf.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        buf.extend_from_slice(body);
    }

    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);

    let mut burst = Vec::new();
    push_frame(&mut burst, b'P', b"\0SELECT 1\0\0\0");
    push_frame(&mut burst, b'B', b"\0\0\0\0\0\0\0\0");
    push_frame(&mut burst, b'E', b"\0\0\0\0\0");
    push_frame(&mut burst, b'S', b"");
    push_frame(&mut burst, b'X', b"");
    client.write_all(&burst).expect("write burst");

    run(&mut ctx, &mut session).expect("run");
    session.close();
    drop(ctx);
    drop(shared_io);

    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    // ParseComplete('1'), BindComplete('2'), DataRow('D'), CommandComplete('C'), ReadyForQuery('Z')
    let mut tags = Vec::new();
    let mut pos = 0;
    while pos < resp.len() {
        tags.push(resp[pos]);
        let len = u32::from_be_bytes(resp[pos + 1..pos + 5].try_into().expect("len")) as usize;
        pos += 1 + len;
    }
    assert_eq!(tags, vec![b'1', b'2', b'D', b'C', b'Z']);
}

fn push_frame(buf: &mut Vec<u8>, tag: u8, body: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    buf.extend_from_slice(body);
}

fn parse_frames(buf: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let len = u32::from_be_bytes(buf[pos + 1..pos + 5].try_into().expect("len")) as usize;
        out.push((buf[pos], buf[pos + 5..pos + 1 + len].to_vec()));
        pos += 1 + len;
    }
    out
}

#[test]
fn tx_pool_reset_syncs_parameter_status_and_codec() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let pool = crate::pool::ConnectionPool::new(
        crate::pool::PoolConfig {
            mode: crate::pool::PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 1,
            wait_timeout: Duration::from_millis(200),
            reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
        },
        vec![crate::pool::PoolSlot { id: 0 }],
    )
    .expect("pool");
    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
    ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool));

    let mut req = Vec::new();
    // First cycle enters a txn so LATIN1 is actually reported to the client before Z('T').
    push_frame(&mut req, b'Q', b"BEGIN; SET client_encoding = 'LATIN1'\0");
    // Second cycle commits to Idle, triggering DISCARD ALL which must emit UTF8 strictly before Z('I').
    push_frame(&mut req, b'Q', b"COMMIT\0");
    push_frame(&mut req, b'X', b"");
    client.write_all(&req).expect("write");
    run(&mut ctx, &mut session).expect("run");
    assert_eq!(shared_io.borrow().codec, session.text_codec().expect("utf8 codec"));
    drop(ctx);
    drop(shared_io);

    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    let frames = parse_frames(&resp);
    let ready_idx = frames.iter().position(|(t, b)| *t == b'Z' && b == b"I").expect("ReadyForQuery I");
    let last_enc_idx = frames
        .iter()
        .rposition(|(t, b)| *t == b'S' && b == b"client_encoding\0UTF8\0")
        .expect("reset must emit client_encoding=UTF8");
    assert!(last_enc_idx < ready_idx, "ParameterStatus UTF8 must precede ReadyForQuery('I'): {frames:?}");
}

#[test]
fn tx_pool_reset_select_leaks_zero_rows() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let pool = crate::pool::ConnectionPool::new(
        crate::pool::PoolConfig {
            mode: crate::pool::PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 1,
            wait_timeout: Duration::from_millis(200),
            reset_sql: "SELECT 'leaked_secret'".into(),
        },
        vec![crate::pool::PoolSlot { id: 0 }],
    )
    .expect("pool");
    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let row_sink = crate::row_sink::install(&mut session, &shared_io);
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
    ctx.rows = Some(row_sink);
    ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool));

    let mut req = Vec::new();
    push_frame(&mut req, b'Q', b"SELECT 'visible'\0");
    push_frame(&mut req, b'X', b"");
    client.write_all(&req).expect("write");
    run(&mut ctx, &mut session).expect("run");
    session.close();
    drop(ctx);
    drop(shared_io);

    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    assert!(!resp.windows(13).any(|w| w == b"leaked_secret"), "reset_sql SELECT leaked row bytes");
    let frames = parse_frames(&resp);
    let tags: Vec<u8> = frames.iter().map(|(t, _)| *t).collect();
    assert_eq!(tags, vec![b'T', b'D', b'C', b'Z']);
}

#[test]
fn tx_pool_reset_leaving_in_txn_discards_slot_and_fatals() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let metrics = Arc::new(crate::metrics::MetricsRegistry::new());
    let pool = crate::pool::ConnectionPool::new(
        crate::pool::PoolConfig {
            mode: crate::pool::PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 1,
            wait_timeout: Duration::from_millis(200),
            reset_sql: "BEGIN".into(),
        },
        vec![crate::pool::PoolSlot { id: 0 }],
    )
    .expect("pool");
    let db = pgarbor::Database::in_memory().expect("db");
    let mut cfg = crate::ServerConfig::loopback("main");
    cfg.metrics = Some(Arc::clone(&metrics));
    let shared = Arc::new(crate::shared::Shared::new(db, cfg));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
    ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool.clone()));

    let mut req = Vec::new();
    push_frame(&mut req, b'Q', b"SELECT 1\0");
    client.write_all(&req).expect("write");
    let err = run(&mut ctx, &mut session).expect_err("run returns fatal error");
    match err {
        WireError::Pg(pg) => {
            assert_eq!(pg.severity, Severity::Fatal);
            assert_eq!(pg.sqlstate.code(), "25001");
        }
        other => panic!("expected fatal 25001, got {other:?}"),
    }
    drop(ctx);
    drop(shared_io);

    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    assert!(!parse_frames(&resp).iter().any(|(t, b)| *t == b'Z' && b == b"I"), "must not send ReadyForQuery('I')");
    let snap = pool.stats().snapshot();
    assert_eq!(snap.active, 0);
    assert_eq!(snap.idle, 0, "slot must be discarded when reset leaves InTransaction");
    assert_eq!(snap.resets_total, 0);
}

#[test]
fn tx_pool_sync_while_skipping_skips_checkout() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let pool = crate::pool::ConnectionPool::new(
        crate::pool::PoolConfig {
            mode: crate::pool::PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 1,
            wait_timeout: Duration::from_millis(50),
            reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
        },
        vec![crate::pool::PoolSlot { id: 0 }],
    )
    .expect("pool");
    let _held = pool.acquire().expect("hold only slot");

    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
    ctx.pool_state = Some(crate::pool::ClientPoolState::new(pool.clone()));
    ctx.skipping_until_sync = true;

    let mut req = Vec::new();
    push_frame(&mut req, b'S', b"");
    push_frame(&mut req, b'X', b"");
    client.write_all(&req).expect("write");
    run(&mut ctx, &mut session).expect("run");
    assert!(!ctx.skipping_until_sync);
    drop(ctx);
    drop(shared_io);

    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    assert!(!resp.windows(6).any(|w| w == b"C53300"), "Sync while skipping must not checkout");
    assert_eq!(parse_frames(&resp).last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
}

#[test]
fn malformed_non_extended_frame_routes_through_finish_command_cycle() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let pool = crate::pool::ConnectionPool::new(
        crate::pool::PoolConfig {
            mode: crate::pool::PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 1,
            wait_timeout: Duration::from_millis(200),
            reset_sql: crate::pool::DEFAULT_RESET_SQL.into(),
        },
        vec![crate::pool::PoolSlot { id: 0 }],
    )
    .expect("pool");
    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    io.codec = session.text_codec().expect("codec");
    // Dirty session state so we verify DISCARD ALL runs on malformed non-extended Q frame.
    session.simple_query("SET work_mem = '128MB'").expect("set work_mem");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);
    let mut pool_state = crate::pool::ClientPoolState::new(pool.clone());
    pool_state.begin_statement().expect("acquire slot");
    ctx.pool_state = Some(pool_state);

    // Send a malformed Query frame (missing NUL terminator) followed by Terminate.
    let mut req = Vec::new();
    push_frame(&mut req, b'Q', b"SELECT 1");
    push_frame(&mut req, b'X', b"");
    client.write_all(&req).expect("write");
    run(&mut ctx, &mut session).expect("run");

    let snap = pool.stats().snapshot();
    assert_eq!(snap.active, 0, "tx-pool slot must be released after malformed non-extended frame");
    assert_eq!(snap.idle, 1, "tx-pool slot must return to idle");
    assert_eq!(snap.resets_total, 1, "DISCARD ALL must run once");
    assert_ne!(session.setting("work_mem").expect("work_mem"), "128MB");

    drop(ctx);
    drop(shared_io);
    let mut resp = Vec::new();
    client.read_to_end(&mut resp).expect("read");
    let frames = parse_frames(&resp);
    assert!(frames.iter().any(|(t, _)| *t == b'E'), "expected error response: {frames:?}");
    assert_eq!(frames.last().map(|(t, b)| (*t, b.as_slice())), Some((b'Z', &b"I"[..])));
}

#[test]
fn peer_disconnected_detects_closed_tcp_and_respects_buffered_data() {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    let cfg = crate::ServerConfig::loopback("main");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");

    // Live idle peer is not disconnected; closing it flips the check to true.
    let client = TcpStream::connect(addr).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    let io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &cfg).expect("io");
    assert!(!io.check_peer_disconnected());
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !io.check_peer_disconnected() {
        assert!(Instant::now() < deadline, "expected peer disconnect to be detected");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Buffered partial bytes suppress disconnect reporting so poll surfaces UnexpectedEof.
    let mut client2 = TcpStream::connect(addr).expect("connect2");
    let (server2, _) = listener.accept().expect("accept2");
    let mut io2 = ConnIo::new(crate::transport::Stream::Tcp(server2), 2, &cfg).expect("io2");
    client2.write_all(b"Q\0\0").expect("write partial");
    assert_eq!(io2.poll(Some(Duration::from_millis(20))).expect("poll"), Polled::TimedOut);
    assert!(io2.has_buffered_input());
    drop(client2);
    assert!(!io2.check_peer_disconnected());
}

#[test]
fn client_connection_check_interval_exits_on_peer_disconnect() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    let db = pgarbor::Database::in_memory().expect("db");
    let shared = Arc::new(crate::shared::Shared::new(db, crate::ServerConfig::loopback("main")));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let client = TcpStream::connect(addr).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    let mut io = ConnIo::new(crate::transport::Stream::Tcp(server), 1, &shared.config).expect("io");
    let mut session = shared.db.session_on(&shared.config.branch_ref(), pgarbor::SessionOptions::default()).expect("session");
    assert_eq!(client_connection_check_interval(&session), Duration::ZERO);
    session.simple_query("SET client_connection_check_interval = '20ms'").expect("set check interval");
    assert_eq!(client_connection_check_interval(&session), Duration::from_millis(20));

    io.codec = session.text_codec().expect("codec");
    let initial = session.startup_param_status().expect("startup params");
    let shared_io = Rc::new(RefCell::new(io));
    let mut ctx = SessionCtx::new(Rc::clone(&shared_io), &shared, &initial);

    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        drop(client);
    });
    run(&mut ctx, &mut session).expect("run should exit cleanly on disconnect");
    closer.join().expect("join closer");
    session.close();
}
