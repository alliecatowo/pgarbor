use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use super::*;
use crate::client::WireClient;
use crate::pgoutput::{PgOutputDecoder, PgOutputMessage, PgOutputTupleValue};
use crate::repl_proto::{
    decode_copy_both_message, encode_copy_both_message, parse_lsn, CopyBothMessage,
};
use crate::server::Server;
use crate::ServerConfig;

fn write_startup(stream: &mut TcpStream, params: &[(&str, &str)]) {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    for (k, v) in params {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let len = (body.len() + 4) as u32;
    stream.write_all(&len.to_be_bytes()).expect("startup len");
    stream.write_all(&body).expect("startup body");
    stream.flush().expect("startup flush");
}

fn write_msg(stream: &mut TcpStream, tag: u8, body: &[u8]) {
    let len = (body.len() + 4) as u32;
    stream.write_all(&[tag]).expect("tag");
    stream.write_all(&len.to_be_bytes()).expect("len");
    stream.write_all(body).expect("body");
    stream.flush().expect("flush");
}

fn write_query(stream: &mut TcpStream, sql: &str) {
    let mut b = sql.as_bytes().to_vec();
    b.push(0);
    write_msg(stream, b'Q', &b);
}

fn read_msg(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read hdr");
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    assert!(len >= 4);
    let mut body = vec![0u8; len - 4];
    if !body.is_empty() {
        stream.read_exact(&mut body).expect("read body");
    }
    (hdr[0], body)
}

fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let (tag, body) = read_msg(stream);
        out.push((tag, body));
        if tag == b'Z' {
            return out;
        }
    }
}

fn decode_data_row(body: &[u8]) -> Vec<Option<String>> {
    let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut out = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let n = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if n < 0 {
            out.push(None);
        } else {
            let n = n as usize;
            out.push(Some(String::from_utf8(body[pos..pos + n].to_vec()).expect("utf8")));
            pos += n;
        }
    }
    out
}

fn connect_plain_repl(addr: SocketAddr, mode: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    write_startup(
        &mut s,
        &[("user", "postgres"), ("database", "postgres"), ("replication", mode)],
    );
    s
}

#[test]
fn physical_replication_startup_stays_rejected() {
    let db = Database::in_memory().expect("db");
    let srv = Server::start(db, ServerConfig::loopback("main")).expect("start");
    let addr = srv.tcp_addr().expect("addr");

    let mut s = connect_plain_repl(addr, "true");
    let (tag, body) = read_msg(&mut s);
    assert_eq!(tag, b'E');
    assert!(body.windows(5).any(|w| w == b"0A000"), "expected 0A000 error");
    srv.shutdown().expect("shutdown");
}

#[test]
fn unprivileged_role_cannot_start_logical_walsender() {
    let db = Database::in_memory().expect("db");
    {
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("seed");
        s.simple_query("CREATE ROLE lowpriv LOGIN; CREATE ROLE replpriv LOGIN REPLICATION;")
            .expect("roles");
        s.close();
    }
    let srv = Server::start(db, ServerConfig::loopback("main")).expect("start");
    let addr = srv.tcp_addr().expect("addr");

    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    write_startup(
        &mut s,
        &[("user", "lowpriv"), ("database", "postgres"), ("replication", "database")],
    );
    let mut saw_denied = false;
    for _ in 0..32 {
        let (tag, body) = read_msg(&mut s);
        if tag == b'E' {
            assert!(body.windows(5).any(|w| w == b"42501"), "expected 42501, got {body:?}");
            saw_denied = true;
            break;
        }
    }
    assert!(saw_denied, "expected lowpriv walsender to be rejected with 42501");

    // Role with REPLICATION attribute succeeds.
    let mut r = TcpStream::connect(addr).expect("connect replpriv");
    r.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    write_startup(
        &mut r,
        &[("user", "replpriv"), ("database", "postgres"), ("replication", "database")],
    );
    let startup = read_until_ready(&mut r);
    assert!(!startup.iter().any(|(t, _)| *t == b'E'), "replpriv startup failed: {startup:?}");
    write_msg(&mut r, b'X', &[]);
    srv.shutdown().expect("shutdown");
}

#[test]
fn logical_replication_end_to_end_pgoutput_streaming() {
    let db = Database::in_memory().expect("db");
    let mut cfg = ServerConfig::loopback("main");
    cfg.command_line_gucs.push(("wal_level".into(), "logical".into()));
    let srv = Server::start(db, cfg).expect("start");
    let addr = srv.tcp_addr().expect("addr");

    // Setup tables and publication using normal SQL session.
    let mut sql_client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("sql");
    let setup = sql_client
        .simple_query(
            "CREATE TABLE pub_t (id int primary key, name text); \
             CREATE TABLE unpub_t (id int primary key, name text); \
             CREATE PUBLICATION pub FOR TABLE pub_t;",
        )
        .expect("setup");
    assert!(setup.error.is_none(), "setup error: {:?}", setup.error);

    // Open replication=database connection.
    let mut repl = connect_plain_repl(addr, "database");
    let startup = read_until_ready(&mut repl);
    assert!(!startup.iter().any(|(t, _)| *t == b'E'), "startup error: {startup:?}");

    // IDENTIFY_SYSTEM.
    write_query(&mut repl, "IDENTIFY_SYSTEM");
    let id_msgs = read_until_ready(&mut repl);
    assert!(!id_msgs.iter().any(|(t, _)| *t == b'E'));
    let id_row = id_msgs
        .iter()
        .find(|(t, _)| *t == b'D')
        .map(|(_, b)| decode_data_row(b))
        .expect("IDENTIFY_SYSTEM row");
    assert_eq!(id_row.len(), 4);
    assert_eq!(id_row[1].as_deref(), Some("1"));
    assert!(parse_lsn(id_row[2].as_deref().unwrap()).is_ok());
    assert_eq!(id_row[3].as_deref(), Some("postgres"));

    // Physical command rejected with 0A000.
    write_query(&mut repl, "BASE_BACKUP");
    let bb_msgs = read_until_ready(&mut repl);
    assert!(bb_msgs.iter().any(|(t, b)| *t == b'E' && b.windows(5).any(|w| w == b"0A000")));

    // CREATE_REPLICATION_SLOT.
    write_query(&mut repl, "CREATE_REPLICATION_SLOT s1 LOGICAL pgoutput");
    let slot_msgs = read_until_ready(&mut repl);
    assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'), "create slot err: {slot_msgs:?}");
    let slot_row = slot_msgs
        .iter()
        .find(|(t, _)| *t == b'D')
        .map(|(_, b)| decode_data_row(b))
        .expect("slot row");
    assert_eq!(slot_row[0].as_deref(), Some("s1"));
    assert_eq!(slot_row[3].as_deref(), Some("pgoutput"));

    // START_REPLICATION -> CopyBothResponse ('W').
    write_query(
        &mut repl,
        "START_REPLICATION SLOT s1 LOGICAL 0/0 (proto_version '1', publication_names 'pub')",
    );
    let (cb_tag, _) = read_msg(&mut repl);
    assert_eq!(cb_tag, b'W', "expected CopyBothResponse");

    // Commit INSERT, UPDATE, DELETE on published table, plus a write to unpublished table and a ROLLBACK.
    for stmt in [
        "INSERT INTO pub_t VALUES (1, 'alice')",
        "INSERT INTO unpub_t VALUES (99, 'hidden')",
        "UPDATE pub_t SET name = 'alice2' WHERE id = 1",
        "DELETE FROM pub_t WHERE id = 1",
        "BEGIN; INSERT INTO pub_t VALUES (2, 'rolledback'); ROLLBACK",
    ] {
        let dml = sql_client.simple_query(stmt).expect("dml");
        assert!(dml.error.is_none(), "dml error for {stmt}: {:?}", dml.error);
    }

    // Decode pgoutput messages from XLogData ('w') frames.
    let mut decoder = PgOutputDecoder::new(1).expect("decoder");
    let mut decoded = Vec::new();
    let mut last_end_lsn = 0u64;
    while decoded.len() < 10 {
        let (tag, body) = read_msg(&mut repl);
        assert_eq!(tag, b'd', "expected CopyData");
        match decode_copy_both_message(&body).expect("copyboth") {
            CopyBothMessage::XLogData { wal_end, data, .. } => {
                last_end_lsn = last_end_lsn.max(wal_end);
                decoded.push(decoder.decode(&data).expect("pgoutput decode"));
            }
            CopyBothMessage::PrimaryKeepalive { .. } => {}
            other => panic!("unexpected copyboth message: {other:?}"),
        }
    }

    // Expect Begin, Relation, Insert, Update, Delete, Commit (and nothing from unpub_t or ROLLBACK).
    assert!(matches!(decoded[0], PgOutputMessage::Begin { .. }));
    assert!(matches!(
        &decoded[1],
        PgOutputMessage::Relation { relation, .. } if relation.name == "pub_t"
    ));
    assert!(matches!(
        &decoded[2],
        PgOutputMessage::Insert { new_tuple, .. }
            if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("alice".into())]
    ));
    assert!(matches!(decoded[3], PgOutputMessage::Commit { .. }));
    assert!(matches!(decoded[4], PgOutputMessage::Begin { .. }));
    assert!(matches!(
        &decoded[5],
        PgOutputMessage::Update { new_tuple, .. }
            if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("alice2".into())]
    ));
    assert!(matches!(decoded[6], PgOutputMessage::Commit { .. }));
    assert!(matches!(decoded[7], PgOutputMessage::Begin { .. }));
    assert!(matches!(decoded[8], PgOutputMessage::Delete { .. }));
    assert!(matches!(decoded[9], PgOutputMessage::Commit { .. }));

    // Send StandbyStatusUpdate with reply_requested=true and expect PrimaryKeepalive ('k').
    let status = encode_copy_both_message(&CopyBothMessage::StandbyStatusUpdate {
        write_lsn: last_end_lsn,
        flush_lsn: last_end_lsn,
        apply_lsn: last_end_lsn,
        client_time_us: 0,
        reply_requested: true,
    });
    write_msg(&mut repl, b'd', &status);
    let (ktag, kbody) = read_msg(&mut repl);
    assert_eq!(ktag, b'd');
    assert!(matches!(
        decode_copy_both_message(&kbody).expect("keepalive"),
        CopyBothMessage::PrimaryKeepalive { wal_end, .. } if wal_end >= last_end_lsn
    ));

    // Send CopyDone -> exits CopyBoth cleanly back to ReadyForQuery.
    write_msg(&mut repl, b'c', &[]);
    let end_msgs = read_until_ready(&mut repl);
    assert!(end_msgs.iter().any(|(t, _)| *t == b'c'));
    assert!(end_msgs.iter().any(|(t, _)| *t == b'C'));

    // DROP_REPLICATION_SLOT succeeds after CopyDone released active_pid.
    write_query(&mut repl, "DROP_REPLICATION_SLOT s1");
    let drop_msgs = read_until_ready(&mut repl);
    assert!(!drop_msgs.iter().any(|(t, _)| *t == b'E'), "drop err: {drop_msgs:?}");

    // Terminate cleanly.
    write_msg(&mut repl, b'X', &[]);
    let _ = sql_client.terminate();
    srv.shutdown().expect("shutdown");
}

#[test]
fn walsender_dispatches_sql_enforces_wal_level_and_uses_flush_lsn() {
    // Default wal_level is `replica`: CREATE_REPLICATION_SLOT must be rejected.
    let db = Database::in_memory().expect("db");
    let srv = Server::start(db, ServerConfig::loopback("main")).expect("start");
    let addr = srv.tcp_addr().expect("addr");
    let mut repl = connect_plain_repl(addr, "database");
    let startup = read_until_ready(&mut repl);
    assert!(!startup.iter().any(|(t, _)| *t == b'E'));

    // Ordinary SQL query runs through simple_query::handle instead of EmptyQueryResponse.
    write_query(&mut repl, "SELECT 1 + 1 AS sum");
    let sql_msgs = read_until_ready(&mut repl);
    assert!(!sql_msgs.iter().any(|(t, _)| *t == b'E'), "sql error: {sql_msgs:?}");
    assert!(!sql_msgs.iter().any(|(t, _)| *t == b'I'), "must not emit EmptyQueryResponse: {sql_msgs:?}");
    let row = sql_msgs.iter().find(|(t, _)| *t == b'D').map(|(_, b)| decode_data_row(b)).expect("row");
    assert_eq!(row, vec![Some("2".to_string())]);

    // Empty query still returns EmptyQueryResponse.
    write_query(&mut repl, "");
    let empty_msgs = read_until_ready(&mut repl);
    assert!(empty_msgs.iter().any(|(t, _)| *t == b'I'), "expected EmptyQueryResponse: {empty_msgs:?}");

    // CREATE_REPLICATION_SLOT fails when wal_level != logical.
    write_query(&mut repl, "CREATE_REPLICATION_SLOT s_bad LOGICAL pgoutput");
    let bad_msgs = read_until_ready(&mut repl);
    assert!(
        bad_msgs.iter().any(|(t, b)| *t == b'E' && b.windows(5).any(|w| w == b"55000")),
        "expected 55000 when wal_level != logical: {bad_msgs:?}"
    );
    write_msg(&mut repl, b'X', &[]);
    srv.shutdown().expect("shutdown");

    // StandbyStatusUpdate advances confirmed_flush_lsn using flush_lsn only (not apply_lsn).
    let db2 = Database::in_memory().expect("db2");
    let mut cfg2 = ServerConfig::loopback("main");
    cfg2.command_line_gucs.push(("wal_level".into(), "logical".into()));
    let srv2 = Server::start(db2.clone(), cfg2).expect("start2");
    let addr2 = srv2.tcp_addr().expect("addr2");
    let mut repl2 = connect_plain_repl(addr2, "database");
    let _ = read_until_ready(&mut repl2);

    write_query(&mut repl2, "CREATE_REPLICATION_SLOT s_flush LOGICAL pgoutput");
    let slot_msgs = read_until_ready(&mut repl2);
    assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'), "create slot err: {slot_msgs:?}");
    write_query(
        &mut repl2,
        "START_REPLICATION SLOT s_flush LOGICAL 0/0 (proto_version '1', publication_names 'pub')",
    );
    let (cb_tag, cb_body) = read_msg(&mut repl2);
    assert_eq!(cb_tag, b'W', "expected CopyBothResponse, got {:?}: {:?}", cb_tag as char, String::from_utf8_lossy(&cb_body));

    let flush_lsn = 0x0000_0000_0001_0000u64;
    let apply_lsn = 0x0000_0000_0009_0000u64;
    let status = encode_copy_both_message(&CopyBothMessage::StandbyStatusUpdate {
        write_lsn: apply_lsn,
        flush_lsn,
        apply_lsn,
        client_time_us: 0,
        reply_requested: true,
    });
    write_msg(&mut repl2, b'd', &status);
    let (ktag, _) = read_msg(&mut repl2);
    assert_eq!(ktag, b'd');

    let slot = db2.engine().logical_slots().get_slot("s_flush").expect("slot exists");
    assert_eq!(slot.confirmed_flush_lsn, flush_lsn, "confirmed_flush_lsn must not advance to apply_lsn");

    write_msg(&mut repl2, b'c', &[]);
    let _ = read_until_ready(&mut repl2);
    write_msg(&mut repl2, b'X', &[]);
    srv2.shutdown().expect("shutdown2");
}

#[test]
fn walsender_registers_transitions_updates_lsns_and_unregisters_on_drop() {
    let db = Database::in_memory().expect("db");
    let mut cfg = ServerConfig::loopback("main");
    cfg.command_line_gucs.push(("wal_level".into(), "logical".into()));
    let branch_id = db.engine().branches().get(&BranchRef::name("main")).expect("main branch").id;
    let srv = Server::start(db.clone(), cfg).expect("start");
    let addr = srv.tcp_addr().expect("addr");

    let mut sql_client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("sql");
    let setup = sql_client
        .simple_query("CREATE TABLE ws_t (id int primary key); CREATE PUBLICATION ws_pub FOR TABLE ws_t;")
        .expect("setup");
    assert!(setup.error.is_none(), "setup error: {:?}", setup.error);

    let mut repl = TcpStream::connect(addr).expect("connect");
    repl.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
    write_startup(
        &mut repl,
        &[
            ("user", "postgres"),
            ("database", "postgres"),
            ("replication", "database"),
            ("application_name", "ws-test-app"),
        ],
    );
    let _ = read_until_ready(&mut repl);

    // Sending IDENTIFY_SYSTEM guarantees run_walsender_loop has registered the guard.
    write_query(&mut repl, "IDENTIFY_SYSTEM");
    let _ = read_until_ready(&mut repl);
    let rows = db.engine().walsenders().snapshot_for_branch(branch_id);
    assert_eq!(rows.len(), 1, "expected 1 active walsender: {rows:?}");
    let ws = &rows[0];
    assert_eq!(ws.branch, branch_id);
    assert_eq!(ws.usename.as_deref(), Some("postgres"));
    assert!(ws.usesysid.is_some());
    assert_eq!(ws.application_name, "ws-test-app");
    assert_eq!(ws.client_addr.as_deref(), Some("127.0.0.1"));
    assert!(ws.client_port.is_some_and(|p| p > 0));
    assert!(ws.backend_start > 0);
    assert_eq!(ws.state, "startup");
    assert_eq!(ws.sync_priority, 0);
    assert_eq!(ws.sync_state, "async");
    assert_eq!(ws.sent_lsn, None);

    write_query(&mut repl, "CREATE_REPLICATION_SLOT ws_slot LOGICAL pgoutput");
    let slot_msgs = read_until_ready(&mut repl);
    assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'), "create slot err: {slot_msgs:?}");

    write_query(
        &mut repl,
        "START_REPLICATION SLOT ws_slot LOGICAL 0/0 (proto_version '1', publication_names 'ws_pub')",
    );
    let (cb_tag, _) = read_msg(&mut repl);
    assert_eq!(cb_tag, b'W');
    let streaming = db.engine().walsenders().snapshot_for_branch(branch_id);
    assert_eq!(streaming.len(), 1);
    assert_eq!(streaming[0].state, "streaming");

    let dml = sql_client.simple_query("INSERT INTO ws_t VALUES (1)").expect("insert");
    assert!(dml.error.is_none(), "insert err: {:?}", dml.error);
    let mut last_end_lsn = 0u64;
    for _ in 0..4 {
        let (tag, body) = read_msg(&mut repl);
        assert_eq!(tag, b'd');
        if let CopyBothMessage::XLogData { wal_end, .. } = decode_copy_both_message(&body).expect("copyboth") {
            last_end_lsn = last_end_lsn.max(wal_end);
        }
    }
    assert!(last_end_lsn > 0);
    let after_send = db.engine().walsenders().snapshot_for_branch(branch_id);
    assert_eq!(after_send[0].sent_lsn, Some(last_end_lsn));

    let write_lsn = last_end_lsn;
    let flush_lsn = last_end_lsn.saturating_sub(1);
    let replay_lsn = last_end_lsn.saturating_sub(2);
    let status = encode_copy_both_message(&CopyBothMessage::StandbyStatusUpdate {
        write_lsn,
        flush_lsn,
        apply_lsn: replay_lsn,
        client_time_us: 0,
        reply_requested: true,
    });
    write_msg(&mut repl, b'd', &status);
    let (ktag, _) = read_msg(&mut repl);
    assert_eq!(ktag, b'd');

    let after_status = db.engine().walsenders().snapshot_for_branch(branch_id);
    assert_eq!(after_status[0].write_lsn, Some(write_lsn));
    assert_eq!(after_status[0].flush_lsn, Some(flush_lsn));
    assert_eq!(after_status[0].replay_lsn, Some(replay_lsn));
    assert!(after_status[0].reply_time.is_some());

    // CopyDone returns state to "startup".
    write_msg(&mut repl, b'c', &[]);
    let _ = read_until_ready(&mut repl);
    let after_done = db.engine().walsenders().snapshot_for_branch(branch_id);
    assert_eq!(after_done.len(), 1);
    assert_eq!(after_done[0].state, "startup");

    // Disconnect unregisters the guard automatically.
    write_msg(&mut repl, b'X', &[]);
    drop(repl);
    let deadline = pgarbor_common::time::Instant::now() + Duration::from_secs(2);
    while !db.engine().walsenders().snapshot_for_branch(branch_id).is_empty() {
        assert!(pgarbor_common::time::Instant::now() < deadline, "walsender guard was not dropped on disconnect");
        std::thread::sleep(Duration::from_millis(10));
    }

    let _ = sql_client.terminate();
    srv.shutdown().expect("shutdown");
}

#[test]
fn wal_sender_timeout_and_keepalive_helpers() {
    assert_eq!(wal_sender_keepalive_interval(Duration::ZERO), None);
    assert_eq!(
        wal_sender_keepalive_interval(Duration::from_millis(40)),
        Some(Duration::from_millis(50))
    );
    assert_eq!(
        wal_sender_keepalive_interval(Duration::from_millis(400)),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        wal_sender_keepalive_interval(Duration::from_secs(60)),
        Some(KEEPALIVE_INTERVAL)
    );

    let default_db = Database::in_memory().expect("default db");
    let default_shared = crate::shared::Shared::new(default_db, ServerConfig::loopback("main"));
    assert_eq!(resolve_wal_sender_timeout(&default_shared), DEFAULT_WAL_SENDER_TIMEOUT);

    let disabled_db = Database::create(
        "memory.pga",
        pgarbor::OpenOptions {
            settings: vec![("wal_sender_timeout".into(), "0".into())],
            ..pgarbor::OpenOptions::in_memory()
        },
    )
    .expect("disabled db");
    let disabled_shared = crate::shared::Shared::new(disabled_db, ServerConfig::loopback("main"));
    assert_eq!(resolve_wal_sender_timeout(&disabled_shared), Duration::ZERO);

    let short_db = Database::create(
        "memory.pga",
        pgarbor::OpenOptions {
            settings: vec![("wal_sender_timeout".into(), "250ms".into())],
            ..pgarbor::OpenOptions::in_memory()
        },
    )
    .expect("short db");
    let short_shared = crate::shared::Shared::new(short_db, ServerConfig::loopback("main"));
    assert_eq!(resolve_wal_sender_timeout(&short_shared), Duration::from_millis(250));
}

#[test]
fn walsender_sends_keepalive_reply_requested_and_times_out() {
    let db = Database::create(
        "memory.pga",
        pgarbor::OpenOptions {
            settings: vec![
                ("wal_level".into(), "logical".into()),
                ("wal_sender_timeout".into(), "200ms".into()),
            ],
            ..pgarbor::OpenOptions::in_memory()
        },
    )
    .expect("db");
    let mut cfg = ServerConfig::loopback("main");
    cfg.command_line_gucs.push(("wal_level".into(), "logical".into()));
    let branch_id = db.engine().branches().get(&BranchRef::name("main")).expect("main branch").id;
    let srv = Server::start(db.clone(), cfg).expect("start");
    let addr = srv.tcp_addr().expect("addr");

    let mut repl = connect_plain_repl(addr, "database");
    repl.set_read_timeout(Some(Duration::from_secs(3))).expect("timeout");
    let _ = read_until_ready(&mut repl);

    write_query(&mut repl, "CREATE_REPLICATION_SLOT ws_to_slot LOGICAL pgoutput");
    let slot_msgs = read_until_ready(&mut repl);
    assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'), "create slot err: {slot_msgs:?}");

    write_query(
        &mut repl,
        "START_REPLICATION SLOT ws_to_slot LOGICAL 0/0 (proto_version '1', publication_names 'pub')",
    );
    let (cb_tag, _) = read_msg(&mut repl);
    assert_eq!(cb_tag, b'W');

    let mut saw_reply_requested = false;
    let mut closed = false;
    let mut hdr = [0u8; 5];
    let deadline = pgarbor_common::time::Instant::now() + Duration::from_secs(3);
    while pgarbor_common::time::Instant::now() < deadline {
        match repl.read_exact(&mut hdr) {
            Ok(()) => {
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let mut body = vec![0u8; len - 4];
                if !body.is_empty() {
                    repl.read_exact(&mut body).expect("body");
                }
                if hdr[0] == b'd'
                    && let Ok(CopyBothMessage::PrimaryKeepalive { reply_requested: true, .. }) =
                        decode_copy_both_message(&body)
                {
                    saw_reply_requested = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof || e.kind() == std::io::ErrorKind::ConnectionReset => {
                closed = true;
                break;
            }
            Err(e) => panic!("unexpected read error: {e}"),
        }
    }
    assert!(saw_reply_requested, "expected PrimaryKeepalive with reply_requested=true");
    assert!(closed, "expected walsender to terminate on wal_sender_timeout");

    let unregister_deadline = pgarbor_common::time::Instant::now() + Duration::from_secs(2);
    while !db.engine().walsenders().snapshot_for_branch(branch_id).is_empty() {
        assert!(pgarbor_common::time::Instant::now() < unregister_deadline, "walsender remained registered");
        std::thread::sleep(Duration::from_millis(10));
    }
    srv.shutdown().expect("shutdown");
}
