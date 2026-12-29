//! `CREATE SUBSCRIPTION` reads a connection URI as libpq does (PostgreSQL 18.7 messages).
use crate::support;
use support::seen;

#[test]
fn uris_libpq_accepts_and_rejects() {
    let (_db, mut s) = crate::support::open_main();
    let mut create = |name: &str, conninfo: &str, connect: bool| {
        seen(&mut s, &format!("CREATE SUBSCRIPTION {name} CONNECTION '{conninfo}' PUBLICATION p WITH (connect={connect})"))
    };
    let accepted = [
        "postgresql://h.invalid/db?ssl=true",
        "postgresql://u:pa?ss@h.invalid/db",
        "postgres://h.invalid/db?application%5Fname=x",
        "postgresql://h/db?requiressl=1",
        "requiressl=1",
        "postgresql://h:abc/db",
        "postgresql://h?x@y",
        "postgresql://",
    ];
    for (i, conninfo) in accepted.iter().enumerate() {
        let got = create(&format!("s{i}"), conninfo, false);
        assert!(!got.contains("invalid"), "{conninfo}: {got}");
    }
    let rejected = [
        ("postgresql://h/db?ssl=false", "invalid URI query parameter: \"ssl\""),
        ("postgresql://h/db?ssl", "missing key/value separator \"=\" in URI query parameter: \"ssl\""),
        ("postgresql://h/db?a=b=c", "extra key/value separator \"=\" in URI query parameter: \"a\""),
        ("postgresql://h/db?host=%zz", "invalid percent-encoded token: \"%zz\""),
        ("postgresql://h/db?host=%00", "forbidden value %00 in percent-encoded value: \"%00\""),
        ("postgresql://u%zz@h/db", "invalid percent-encoded token: \"u%zz\""),
        ("postgresql://[]/db", "IPv6 host address may not be empty in URI: \"postgresql://[]/db\""),
        (
            "postgresql://[a]x/db",
            "unexpected character \"x\" at position 17 in URI (expected \":\" or \"/\"): \"postgresql://[a]x/db\"",
        ),
    ];
    for (conninfo, message) in rejected {
        let got = create("bad", conninfo, false);
        assert!(got.contains(message), "{conninfo}: {got}");
    }
    for (conninfo, message) in [
        ("postgresql://h.invalid:99999/db", "invalid port number: \"99999\""),
        ("postgresql://h.invalid:abc/db", "invalid integer value \"abc\" for connection option \"port\""),
        ("postgresql://h.invalid/db?sslkeylogfile=", "permission denied to set connection option \"sslkeylogfile\""),
    ] {
        let got = create("c", conninfo, true);
        assert!(got.contains(message), "{conninfo}: {got}");
    }
}

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Default)]
struct MockPublisherState {
    startup_params: Vec<HashMap<String, String>>,
    publications: HashMap<String, Vec<(String, String, String)>>,
    table_rows: HashMap<String, Vec<Vec<Option<String>>>>,
    slots: HashSet<String>,
    dropped_slots: Vec<String>,
}

fn pg_msg(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    if tag != 0 {
        out.push(tag);
    }
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn send_rows(sock: &mut TcpStream, cols: &[&str], rows: &[Vec<Option<String>>], tag: &str) {
    let mut desc = (cols.len() as u16).to_be_bytes().to_vec();
    for name in cols {
        desc.extend_from_slice(name.as_bytes());
        desc.push(0);
        // table_oid(4), attnum(2), type_oid(4)=25(text), typlen(2)=-1, typmod(4)=-1, format(2)=0
        desc.extend_from_slice(&0u32.to_be_bytes());
        desc.extend_from_slice(&0i16.to_be_bytes());
        desc.extend_from_slice(&25u32.to_be_bytes());
        desc.extend_from_slice(&(-1i16).to_be_bytes());
        desc.extend_from_slice(&(-1i32).to_be_bytes());
        desc.extend_from_slice(&0i16.to_be_bytes());
    }
    let _ = sock.write_all(&pg_msg(b'T', &desc));
    for row in rows {
        let mut body = (row.len() as u16).to_be_bytes().to_vec();
        for cell in row {
            match cell {
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    body.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    body.extend_from_slice(s.as_bytes());
                }
            }
        }
        let _ = sock.write_all(&pg_msg(b'D', &body));
    }
    let mut c = tag.as_bytes().to_vec();
    c.push(0);
    let _ = sock.write_all(&pg_msg(b'C', &c));
    let _ = sock.write_all(&pg_msg(b'Z', b"I"));
}

fn send_cmd_ok(sock: &mut TcpStream, tag: &str) {
    let mut c = tag.as_bytes().to_vec();
    c.push(0);
    let _ = sock.write_all(&pg_msg(b'C', &c));
    let _ = sock.write_all(&pg_msg(b'Z', b"I"));
}

fn send_err(sock: &mut TcpStream, code: &str, msg: &str) {
    let mut body = Vec::new();
    for (k, v) in [(b'S', "ERROR"), (b'C', code), (b'M', msg)] {
        body.push(k);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let _ = sock.write_all(&pg_msg(b'E', &body));
    let _ = sock.write_all(&pg_msg(b'Z', b"I"));
}

fn read_exact_opt(sock: &mut TcpStream, buf: &mut [u8]) -> bool {
    sock.read_exact(buf).is_ok()
}

fn handle_mock_conn(mut sock: TcpStream, state: Arc<Mutex<MockPublisherState>>) {
    let mut len_buf = [0u8; 4];
    if !read_exact_opt(&mut sock, &mut len_buf) {
        return;
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut startup = vec![0u8; len.saturating_sub(4)];
    if !read_exact_opt(&mut sock, &mut startup) {
        return;
    }
    // Parse startup key/value pairs after 4-byte protocol version.
    let mut params = HashMap::new();
    let mut parts = startup.get(4..).unwrap_or_default().split(|b| *b == 0);
    while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
        if k.is_empty() {
            break;
        }
        params.insert(String::from_utf8_lossy(k).into_owned(), String::from_utf8_lossy(v).into_owned());
    }
    state.lock().unwrap().startup_params.push(params);

    let _ = sock.write_all(&pg_msg(b'R', &0u32.to_be_bytes()));
    let mut ds = b"DateStyle\0ISO, MDY\0".to_vec();
    let _ = sock.write_all(&pg_msg(b'S', &ds));
    ds.clear();
    let _ = sock.write_all(&pg_msg(b'Z', b"I"));

    loop {
        let mut hdr = [0u8; 5];
        if !read_exact_opt(&mut sock, &mut hdr) {
            return;
        }
        let tag = hdr[0];
        let body_len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; body_len.saturating_sub(4)];
        if !read_exact_opt(&mut sock, &mut body) {
            return;
        }
        if tag == b'X' {
            return;
        }
        if tag != b'Q' {
            continue;
        }
        let sql = String::from_utf8_lossy(body.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
        let upper = sql.to_ascii_uppercase();
        let mut st = state.lock().unwrap();
        if upper.starts_with("CREATE_REPLICATION_SLOT ") {
            let slot = sql.split_whitespace().nth(1).unwrap_or_default().trim_matches('"').to_string();
            if !st.slots.insert(slot.clone()) {
                send_err(&mut sock, "42710", &format!("replication slot \"{slot}\" already exists"));
            } else {
                send_rows(
                    &mut sock,
                    &["slot_name", "consistent_point", "snapshot_name", "output_plugin"],
                    &[vec![Some(slot), Some("0/1000".into()), None, Some("pgoutput".into())]],
                    "CREATE_REPLICATION_SLOT",
                );
            }
        } else if upper.starts_with("DROP_REPLICATION_SLOT ") {
            let slot = sql.split_whitespace().nth(1).unwrap_or_default().trim_matches('"').to_string();
            if st.slots.remove(&slot) {
                st.dropped_slots.push(slot);
                send_cmd_ok(&mut sock, "DROP_REPLICATION_SLOT");
            } else {
                send_err(&mut sock, "42704", &format!("replication slot \"{slot}\" does not exist"));
            }
        } else if sql.contains("FROM pg_publication WHERE pubname IN") {
            let rows: Vec<Vec<Option<String>>> = st
                .publications
                .keys()
                .filter(|p| sql.contains(&format!("'{p}'")))
                .map(|p| vec![Some(p.clone())])
                .collect();
            send_rows(&mut sock, &["pubname"], &rows, "SELECT 1");
        } else if sql.contains("FROM pg_publication_tables WHERE pubname IN") {
            let mut rows = Vec::new();
            for (pubname, tbls) in &st.publications {
                if sql.contains(&format!("'{pubname}'")) {
                    for (sch, tbl, cols) in tbls {
                        rows.push(vec![Some(sch.clone()), Some(tbl.clone()), Some(cols.clone())]);
                    }
                }
            }
            send_rows(&mut sock, &["schemaname", "tablename", "attnames"], &rows, "SELECT 1");
        } else if let Some((name, rows)) = st
            .table_rows
            .iter()
            .find(|(tbl, _)| sql.contains(&format!("public.{tbl}")) || sql.contains(&format!("\"public\".\"{tbl}\"")))
        {
            let _ = name;
            send_rows(&mut sock, &["id", "val"], rows, "SELECT 1");
        } else {
            send_err(&mut sock, "42601", &format!("unexpected mock query: {sql}"));
        }
    }
}

fn spawn_mock_publisher(state: Arc<Mutex<MockPublisherState>>) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("local_addr").port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let st = Arc::clone(&state);
                    thread::spawn(move || handle_mock_conn(sock, st));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

#[test]
fn connect_sync_refresh_and_drop_subscription_over_tcp() {
    let state = Arc::new(Mutex::new(MockPublisherState::default()));
    {
        let mut st = state.lock().unwrap();
        st.publications.insert("pub1".into(), vec![("public".into(), "t1".into(), "{id,val}".into())]);
        st.table_rows.insert(
            "t1".into(),
            vec![
                vec![Some("1".into()), Some("alpha".into())],
                vec![Some("2".into()), Some("beta".into())],
            ],
        );
    }
    let (port, stop, handle) = spawn_mock_publisher(Arc::clone(&state));
    let (_db, mut s) = support::open_main();

    // Unreachable port returns 08006.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = s
        .simple_query(&format!(
            "CREATE SUBSCRIPTION unreach CONNECTION 'host=127.0.0.1 port={closed_port} dbname=pubdb sslmode=disable' PUBLICATION pub1"
        ))
        .expect_err("unreachable publisher");
    assert_eq!(e.sqlstate.code(), "08006");
    assert!(e.message.contains("could not connect to the publisher"), "{}", e.message);

    // Offline connect = false still works without touching TCP.
    s.simple_query("CREATE SUBSCRIPTION offline CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)")
        .expect("offline sub");
    assert_eq!(seen(&mut s, "SELECT subenabled FROM pg_subscription WHERE subname = 'offline'"), "f");

    // Local target table t1.
    s.simple_query("CREATE TABLE t1 (id int PRIMARY KEY, val text)").expect("create t1");

    let conninfo = format!("host=127.0.0.1 port={port} dbname=pubdb user=postgres sslmode=disable");

    // Missing remote publication fails with 42704 and creates no slot.
    let e = s
        .simple_query(&format!("CREATE SUBSCRIPTION badpub CONNECTION '{conninfo}' PUBLICATION missing_pub"))
        .expect_err("missing pub");
    assert_eq!(e.sqlstate.code(), "42704");
    assert!(e.message.contains("publication \"missing_pub\" does not exist on the publisher"), "{}", e.message);
    assert!(state.lock().unwrap().slots.is_empty());

    // Missing local table during copy_data fails with 42P01 and cleans up the newly created remote slot.
    {
        let mut st = state.lock().unwrap();
        st.publications.insert("pub_notbl".into(), vec![("public".into(), "no_such_tbl".into(), "{id}".into())]);
    }
    let e = s
        .simple_query(&format!("CREATE SUBSCRIPTION rollback_sub CONNECTION '{conninfo}' PUBLICATION pub_notbl"))
        .expect_err("missing local table");
    assert_eq!(e.sqlstate.code(), "42P01");
    assert!(!state.lock().unwrap().slots.contains("rollback_sub"));

    // Successful CREATE SUBSCRIPTION connects, creates slot, copies initial snapshot rows.
    s.simple_query(&format!("CREATE SUBSCRIPTION sub1 CONNECTION '{conninfo}' PUBLICATION pub1"))
        .expect("create sub1");
    assert_eq!(seen(&mut s, "SELECT subenabled FROM pg_subscription WHERE subname = 'sub1'"), "t");
    assert_eq!(seen(&mut s, "SELECT subslotname FROM pg_subscription WHERE subname = 'sub1'"), "sub1");
    assert_eq!(seen(&mut s, "SELECT id, val FROM t1 ORDER BY id"), "1|alpha; 2|beta");
    {
        let st = state.lock().unwrap();
        assert!(st.slots.contains("sub1"));
        assert!(st.startup_params.iter().any(|p| p.get("replication").map(String::as_str) == Some("database")));
    }

    // Add a new published table t2 on the publisher and REFRESH PUBLICATION copies only t2.
    {
        let mut st = state.lock().unwrap();
        st.publications.get_mut("pub1").unwrap().push(("public".into(), "t2".into(), "{id,val}".into()));
        st.table_rows.insert("t2".into(), vec![vec![Some("10".into()), Some("gamma".into())]]);
    }
    s.simple_query("CREATE TABLE t2 (id int PRIMARY KEY, val text)").expect("create t2");
    s.simple_query("ALTER SUBSCRIPTION sub1 REFRESH PUBLICATION WITH (copy_data = true)")
        .expect("refresh sub1");
    assert_eq!(seen(&mut s, "SELECT id, val FROM t1 ORDER BY id"), "1|alpha; 2|beta");
    assert_eq!(seen(&mut s, "SELECT id, val FROM t2 ORDER BY id"), "10|gamma");

    // DROP SUBSCRIPTION drops the remote slot and removes the catalog entry.
    s.simple_query("DROP SUBSCRIPTION sub1").expect("drop sub1");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_subscription WHERE subname = 'sub1'"), "0");
    {
        let st = state.lock().unwrap();
        assert!(!st.slots.contains("sub1"));
        assert!(st.dropped_slots.contains(&"sub1".to_string()));
    }

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}
