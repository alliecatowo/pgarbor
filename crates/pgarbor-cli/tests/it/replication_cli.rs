use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use pgarbor_wire::client::WireClient;
use pgarbor_wire::pgoutput::{PgOutputDecoder, PgOutputMessage, PgOutputTupleValue};
use pgarbor_wire::repl_proto::{
    decode_copy_both_message, encode_copy_both_message, parse_lsn, CopyBothMessage,
};

use crate::support::{code, path, Cli};

struct ChildGuard(Child);

impl ChildGuard {
    fn terminate(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `self.0.id()` is the PID of the child process owned by this guard; `kill`
            // takes integer arguments and accesses no Rust memory.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.0.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.terminate();
        }
    }
}

fn spawn_line_reader<R: Read + Send + 'static>(reader: R, tx: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
}

fn wait_for_prefix(rx: &mpsc::Receiver<String>, prefix: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return rest.trim().to_owned();
                }
                seen.push(line);
            }
            Err(_) => break,
        }
    }
    panic!("timed out waiting for line starting with {prefix:?}; saw: {seen:?}");
}

fn query_rows(addr: SocketAddr, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let mut c = WireClient::connect_tcp(addr, "postgres", "postgres", None)
        .map_err(|e| format!("connect: {e}"))?;
    let resp = c.simple_query(sql).map_err(|e| format!("query: {e}"))?;
    let _ = c.terminate();
    if let Some(err) = resp.error {
        return Err(format!("{}: {}", err.sqlstate(), err.message()));
    }
    Ok(resp
        .results
        .into_iter()
        .flat_map(|r| r.rows)
        .map(|row| row.into_iter().map(|col| col.map(|b| String::from_utf8_lossy(&b).into_owned())).collect())
        .collect())
}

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
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
}

fn write_msg(stream: &mut TcpStream, tag: u8, body: &[u8]) {
    let len = (body.len() + 4) as u32;
    stream.write_all(&[tag]).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
}

fn write_query(stream: &mut TcpStream, sql: &str) {
    let mut b = sql.as_bytes().to_vec();
    b.push(0);
    write_msg(stream, b'Q', &b);
}

fn read_msg(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).unwrap();
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    if !body.is_empty() {
        stream.read_exact(&mut body).unwrap();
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
            out.push(Some(String::from_utf8(body[pos..pos + n].to_vec()).unwrap()));
            pos += n;
        }
    }
    out
}

#[test]
fn serve_refuses_replication_listen_when_read_only() {
    let c = Cli::new();
    c.init();
    let out = c.run(&[
        "serve",
        path(&c.db),
        "--port",
        "0",
        "--read-only",
        "--no-registry",
        "--replication-listen",
        "127.0.0.1:0",
    ]);
    assert!(!out.status.success(), "expected failure on --read-only + --replication-listen");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("read-only"), "unexpected stderr: {stderr}");
}

#[test]
fn serve_standby_live_streaming_and_promote_failover() {
    let c = Cli::new();
    c.init();
    let standby_db = c.dir.path().join("standby.pga");

    let mut primary = ChildGuard(
        c.command()
            .args([
                "serve",
                path(&c.db),
                "--port",
                "0",
                "--no-registry",
                "--replication-listen",
                "127.0.0.1:0",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn primary serve"),
    );
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    spawn_line_reader(primary.0.stdout.take().unwrap(), out_tx);
    spawn_line_reader(primary.0.stderr.take().unwrap(), err_tx);

    let sql_addr: SocketAddr = wait_for_prefix(&out_rx, "pgarbor: listening on ", Duration::from_secs(15))
        .parse()
        .expect("sql addr");
    let repl_addr: SocketAddr = wait_for_prefix(&err_rx, "pgarbor: replication listening on ", Duration::from_secs(15))
        .parse()
        .expect("repl addr");
    let repl_url = format!("pgarbor-repl://{repl_addr}");

    // Start standby follower pointing at primary's replication listener.
    let mut standby = ChildGuard(
        c.command()
            .args([
                "standby",
                "--primary",
                &repl_url,
                "--data",
                path(&standby_db),
                "--port",
                "0",
                "--reclaim-interval-ms",
                "60000",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn standby"),
    );
    let (sout_tx, sout_rx) = mpsc::channel();
    let (serr_tx, _serr_rx) = mpsc::channel();
    spawn_line_reader(standby.0.stdout.take().unwrap(), sout_tx);
    spawn_line_reader(standby.0.stderr.take().unwrap(), serr_tx);

    let standby_addr: SocketAddr =
        wait_for_prefix(&sout_rx, "pgarbor: standby listening on ", Duration::from_secs(15))
            .parse()
            .expect("standby sql addr");

    // Write commits on primary over SQL wire.
    query_rows(sql_addr, "CREATE TABLE repl_cli (id int primary key, v text)").unwrap();
    query_rows(sql_addr, "INSERT INTO repl_cli VALUES (1, 'live-1')").unwrap();
    query_rows(sql_addr, "INSERT INTO repl_cli VALUES (2, 'live-2')").unwrap();

    // Poll standby until both live commits appear.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(rows) = query_rows(standby_addr, "SELECT id, v FROM repl_cli ORDER BY id") {
            if rows.len() == 2 {
                assert_eq!(
                    rows,
                    vec![
                        vec![Some("1".into()), Some("live-1".into())],
                        vec![Some("2".into()), Some("live-2".into())],
                    ]
                );
                break;
            }
        }
        assert!(Instant::now() < deadline, "standby did not catch up to live primary writes");
        std::thread::sleep(Duration::from_millis(50));
    }

    // Standby must refuse writes (25006).
    let write_err = query_rows(standby_addr, "INSERT INTO repl_cli VALUES (3, 'nope')")
        .expect_err("standby must be read-only");
    assert!(write_err.starts_with("25006:"), "unexpected error: {write_err}");

    // Stop standby and primary, then promote standby to writable primary.
    standby.terminate();
    primary.terminate();

    let promote = c.run(&["--json", "promote", path(&standby_db)]);
    code(&promote, 0);
    let report: serde_json::Value = serde_json::from_slice(&promote.stdout).unwrap();
    assert_eq!(report["new_writer_epoch"], report["old_writer_epoch"].as_u64().unwrap() + 1);
    assert_ne!(report["new_writer_id"], report["old_writer_id"]);

    // Verify promoted DB accepts writes.
    let after = c.run(&[
        "exec",
        path(&standby_db),
        "-c",
        "INSERT INTO repl_cli VALUES (3, 'promoted'); SELECT count(*) FROM repl_cli;",
    ]);
    code(&after, 0);
    assert!(String::from_utf8_lossy(&after.stdout).contains('3'));
}

#[test]
fn serve_logical_replication_pgoutput_end_to_end() {
    let c = Cli::new();
    c.init();

    let mut srv = ChildGuard(
        c.command()
            .args([
                "serve",
                path(&c.db),
                "--port",
                "0",
                "--no-registry",
                "-c",
                "wal_level=logical",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn serve"),
    );
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, _err_rx) = mpsc::channel();
    spawn_line_reader(srv.0.stdout.take().unwrap(), out_tx);
    spawn_line_reader(srv.0.stderr.take().unwrap(), err_tx);
    let sql_addr: SocketAddr = wait_for_prefix(&out_rx, "pgarbor: listening on ", Duration::from_secs(15))
        .parse()
        .expect("sql addr");

    // Prepare schema + publication via SQL.
    query_rows(sql_addr, "CREATE TABLE cdc_t (id int primary key, label text)").unwrap();
    query_rows(sql_addr, "CREATE PUBLICATION pub FOR TABLE cdc_t").unwrap();

    // Open PG v3 logical replication connection.
    let mut repl = TcpStream::connect(sql_addr).unwrap();
    repl.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write_startup(
        &mut repl,
        &[("user", "postgres"), ("database", "postgres"), ("replication", "database")],
    );
    let startup = read_until_ready(&mut repl);
    assert!(!startup.iter().any(|(t, _)| *t == b'E'));

    // IDENTIFY_SYSTEM.
    write_query(&mut repl, "IDENTIFY_SYSTEM");
    let id_msgs = read_until_ready(&mut repl);
    let id_row = id_msgs
        .iter()
        .find(|(t, _)| *t == b'D')
        .map(|(_, b)| decode_data_row(b))
        .expect("IDENTIFY_SYSTEM row");
    assert_eq!(id_row[1].as_deref(), Some("1"));
    assert!(parse_lsn(id_row[2].as_deref().unwrap()).is_ok());

    // CREATE_REPLICATION_SLOT.
    write_query(&mut repl, "CREATE_REPLICATION_SLOT cdc_slot LOGICAL pgoutput");
    let slot_msgs = read_until_ready(&mut repl);
    assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'));

    // START_REPLICATION.
    write_query(
        &mut repl,
        "START_REPLICATION SLOT cdc_slot LOGICAL 0/0 (proto_version '1', publication_names 'pub')",
    );
    let (cb_tag, _) = read_msg(&mut repl);
    assert_eq!(cb_tag, b'W');

    // Commit Insert, Update, Delete on a separate SQL session.
    query_rows(sql_addr, "INSERT INTO cdc_t VALUES (1, 'v1')").unwrap();
    query_rows(sql_addr, "UPDATE cdc_t SET label = 'v2' WHERE id = 1").unwrap();
    query_rows(sql_addr, "DELETE FROM cdc_t WHERE id = 1").unwrap();

    let mut decoder = PgOutputDecoder::new(1).unwrap();
    let mut msgs = Vec::new();
    let mut last_lsn = 0u64;
    while msgs.len() < 10 {
        let (tag, body) = read_msg(&mut repl);
        assert_eq!(tag, b'd');
        if let CopyBothMessage::XLogData { wal_end, data, .. } = decode_copy_both_message(&body).unwrap() {
            last_lsn = last_lsn.max(wal_end);
            msgs.push(decoder.decode(&data).unwrap());
        }
    }

    assert!(matches!(msgs[0], PgOutputMessage::Begin { .. }));
    assert!(matches!(&msgs[1], PgOutputMessage::Relation { relation, .. } if relation.name == "cdc_t"));
    assert!(matches!(
        &msgs[2],
        PgOutputMessage::Insert { new_tuple, .. }
            if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("v1".into())]
    ));
    assert!(matches!(msgs[3], PgOutputMessage::Commit { .. }));
    assert!(matches!(msgs[4], PgOutputMessage::Begin { .. }));
    assert!(matches!(
        &msgs[5],
        PgOutputMessage::Update { new_tuple, .. }
            if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("v2".into())]
    ));
    assert!(matches!(msgs[6], PgOutputMessage::Commit { .. }));
    assert!(matches!(msgs[7], PgOutputMessage::Begin { .. }));
    assert!(matches!(msgs[8], PgOutputMessage::Delete { .. }));
    assert!(matches!(msgs[9], PgOutputMessage::Commit { .. }));

    // Acknowledge LSN and exit cleanly.
    let status = encode_copy_both_message(&CopyBothMessage::StandbyStatusUpdate {
        write_lsn: last_lsn,
        flush_lsn: last_lsn,
        apply_lsn: last_lsn,
        client_time_us: 0,
        reply_requested: false,
    });
    write_msg(&mut repl, b'd', &status);
    write_msg(&mut repl, b'c', &[]);
    let end = read_until_ready(&mut repl);
    assert!(end.iter().any(|(t, _)| *t == b'c'));
    write_msg(&mut repl, b'X', &[]);

    srv.terminate();
}
