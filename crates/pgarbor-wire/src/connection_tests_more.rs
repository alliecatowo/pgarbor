// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::duplex_e2e::{exchange, frame, query, rows, startup};
use super::*;

#[test]
fn log_connections_and_disconnections_silent_by_default() {
    let mut input = startup();
    query(&mut input, "SELECT 1");
    frame(&mut input, b'X', &[]);
    let db = pgarbor::Database::in_memory().expect("database");
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&logs);
    db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
    let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
    let (stream, _output) = crate::transport::scripted(input);
    run_connection(&shared, stream).expect("wire connection");
    assert!(logs.lock().expect("lock").is_empty());
}

#[test]
fn log_connections_all_and_disconnections_emit_pg_lines() {
    let mut input = startup();
    query(&mut input, "SELECT 1");
    frame(&mut input, b'X', &[]);
    let opts = pgarbor::OpenOptions {
        settings: vec![
            ("log_connections".to_owned(), "all".to_owned()),
            ("log_disconnections".to_owned(), "on".to_owned()),
        ],
        ..pgarbor::OpenOptions::default()
    };
    let path = std::env::temp_dir().join(format!("pgarbor-wire-log-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = pgarbor::Database::create(&path, opts).expect("database");
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&logs);
    db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
    let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
    let (stream, _output) = crate::transport::scripted(input);
    run_connection(&shared, stream).expect("wire connection");
    let _ = std::fs::remove_file(&path);
    let out = logs.lock().expect("lock").clone();
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection received: ")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection authenticated: identity=\"postgres\"")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection authorized: user=postgres database=postgres")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection ready: setup time: total=")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  disconnection: session time: ") && l.contains("user=postgres database=postgres")), "got: {out:?}");
}

#[test]
fn log_connections_bool_on_omits_setup_durations() {
    let mut input = startup();
    query(&mut input, "SELECT 1");
    frame(&mut input, b'X', &[]);
    let opts = pgarbor::OpenOptions {
        settings: vec![("log_connections".to_owned(), "on".to_owned())],
        ..pgarbor::OpenOptions::default()
    };
    let path = std::env::temp_dir().join(format!("pgarbor-wire-log-on-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = pgarbor::Database::create(&path, opts).expect("database");
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&logs);
    db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
    let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
    let (stream, _output) = crate::transport::scripted(input);
    run_connection(&shared, stream).expect("wire connection");
    let _ = std::fs::remove_file(&path);
    let out = logs.lock().expect("lock").clone();
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection received: ")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection authenticated: ")), "got: {out:?}");
    assert!(out.iter().any(|l| l.starts_with("LOG:  connection authorized: ")), "got: {out:?}");
    assert!(!out.iter().any(|l| l.starts_with("LOG:  connection ready: ")), "got: {out:?}");
    assert!(!out.iter().any(|l| l.starts_with("LOG:  disconnection: ")), "got: {out:?}");
}

#[test]
fn log_hostname_off_uses_raw_ip_and_on_handles_loopback_cleanly() {
    let local = crate::transport::PeerInfo { addr: None, is_unix: true };
    assert_eq!(format_peer_host(&local, false), "host=[local]");
    assert_eq!(format_peer_host(&local, true), "host=[local]");

    let v4 = crate::transport::PeerInfo {
        addr: Some("127.0.0.1:5432".parse().expect("addr")),
        is_unix: false,
    };
    assert_eq!(format_peer_host(&v4, false), "host=127.0.0.1 port=5432");
    let v4_on = format_peer_host(&v4, true);
    assert!(v4_on.starts_with("host=") && v4_on.ends_with(" port=5432"), "got: {v4_on}");

    let v6 = crate::transport::PeerInfo {
        addr: Some("[::1]:5433".parse().expect("addr")),
        is_unix: false,
    };
    assert_eq!(format_peer_host(&v6, false), "host=::1 port=5433");
    let v6_on = format_peer_host(&v6, true);
    assert!(v6_on.starts_with("host=") && v6_on.ends_with(" port=5433"), "got: {v6_on}");

    let sample_hosts = "# comment\n127.0.0.1\tlocalhost.localdomain localhost\n::1 ip6-localhost\n";
    assert_eq!(
        lookup_hosts_content(sample_hosts, "127.0.0.1".parse().expect("ip")),
        Some("localhost.localdomain".to_owned())
    );
    assert_eq!(
        lookup_hosts_content(sample_hosts, "::ffff:127.0.0.1".parse().expect("ip")),
        Some("localhost.localdomain".to_owned())
    );
    assert_eq!(
        lookup_hosts_content(sample_hosts, "::1".parse().expect("ip")),
        Some("ip6-localhost".to_owned())
    );
    assert_eq!(
        lookup_hosts_content(sample_hosts, "192.0.2.99".parse().expect("ip")),
        None
    );
}

fn repl_startup() -> Vec<u8> {
    let mut body = 196608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0postgres\0database\0postgres\0replication\0database\0\0");
    let mut data = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    data.extend(body);
    data
}

fn error_field(body: &[u8], code: u8) -> Option<String> {
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let tag = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0)? + i;
        if tag == code {
            return std::str::from_utf8(&body[i..end]).ok().map(str::to_owned);
        }
        i = end + 1;
    }
    None
}

#[test]
fn log_replication_commands_silent_by_default() {
    let mut input = repl_startup();
    query(&mut input, "IDENTIFY_SYSTEM");
    frame(&mut input, b'X', &[]);
    let db = pgarbor::Database::in_memory().expect("database");
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&logs);
    db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
    let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
    let (stream, _output) = crate::transport::scripted(input);
    run_connection(&shared, stream).expect("wire connection");
    assert!(logs.lock().expect("lock").is_empty());
}

#[test]
fn log_replication_commands_emits_escaped_command() {
    let mut input = repl_startup();
    query(&mut input, "IDENTIFY_SYSTEM");
    query(&mut input, "SHOW wal_level\r\nforged");
    frame(&mut input, b'X', &[]);
    let opts = pgarbor::OpenOptions {
        settings: vec![("log_replication_commands".to_owned(), "on".to_owned())],
        ..pgarbor::OpenOptions::default()
    };
    let path = std::env::temp_dir().join(format!("pgarbor-wire-repl-log-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = pgarbor::Database::create(&path, opts).expect("database");
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&logs);
    db.on_server_log(move |msg| sink.lock().expect("lock").push(msg.to_owned()));
    let shared = crate::shared::Shared::new(db, crate::ServerConfig::loopback("main"));
    let (stream, _output) = crate::transport::scripted(input);
    run_connection(&shared, stream).expect("wire connection");
    let _ = std::fs::remove_file(&path);
    let out = logs.lock().expect("lock").clone();
    assert!(out.iter().any(|l| l == "LOG:  received replication command: IDENTIFY_SYSTEM"), "got: {out:?}");
    assert!(
        out.iter().any(|l| l == r"LOG:  received replication command: SHOW wal_level\r\nforged"),
        "got: {out:?}"
    );
    assert!(out.iter().all(|l| !l.chars().any(char::is_control)), "raw control char in {out:?}");
}

#[test]
fn exit_on_error_default_off_continues_after_error() {
    let mut input = startup();
    query(&mut input, "SELECT 1/0");
    query(&mut input, "SELECT 42");
    let out = exchange(input);
    let errs: Vec<_> = out.iter().filter(|(t, _)| *t == b'E').collect();
    assert_eq!(errs.len(), 1, "frames: {out:?}");
    assert_eq!(error_field(&errs[0].1, b'S').as_deref(), Some("ERROR"));
    assert_eq!(error_field(&errs[0].1, b'C').as_deref(), Some("22012"));
    assert_eq!(rows(&out), vec![vec![Some("42".into())]]);
    assert_eq!(out.iter().filter(|(t, _)| *t == b'Z').count(), 3);
}

#[test]
fn exit_on_error_on_emits_fatal_and_terminates_simple_and_extended() {
    // Simple query path
    let mut simple = startup();
    query(&mut simple, "SET exit_on_error = on");
    query(&mut simple, "SELECT 1/0");
    query(&mut simple, "SELECT 42");
    let out = exchange(simple);
    let err_pos = out.iter().position(|(t, _)| *t == b'E').expect("error frame");
    assert_eq!(error_field(&out[err_pos].1, b'S').as_deref(), Some("FATAL"));
    assert_eq!(error_field(&out[err_pos].1, b'C').as_deref(), Some("22012"));
    assert!(!out[err_pos + 1..].iter().any(|(t, _)| *t == b'Z'), "no ReadyForQuery after FATAL: {out:?}");
    assert!(rows(&out).is_empty(), "SELECT 42 must not run after FATAL: {out:?}");

    // Extended query path
    let mut ext = startup();
    query(&mut ext, "SET exit_on_error = on");
    frame(&mut ext, b'P', b"\0SELECT 1/0\0\0\0");
    frame(&mut ext, b'B', b"\0\0\0\0\0\0\0\0");
    frame(&mut ext, b'E', b"\0\0\0\0\0");
    frame(&mut ext, b'S', b"");
    query(&mut ext, "SELECT 42");
    let out = exchange(ext);
    let err_pos = out.iter().position(|(t, _)| *t == b'E').expect("error frame");
    assert_eq!(error_field(&out[err_pos].1, b'S').as_deref(), Some("FATAL"));
    assert_eq!(error_field(&out[err_pos].1, b'C').as_deref(), Some("22012"));
    assert!(!out[err_pos + 1..].iter().any(|(t, _)| *t == b'Z'), "no ReadyForQuery after FATAL: {out:?}");
    assert!(rows(&out).is_empty(), "SELECT 42 must not run after FATAL: {out:?}");
}
