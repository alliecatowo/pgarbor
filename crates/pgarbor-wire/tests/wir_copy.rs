//! COPY over the wire (lease WIR-13). The COPY response announces the real overall format and column
//! count, data and notices move in order, also inside a multi-statement string, and a failed COPY leaves
//! the session usable unless the client's messages are out of step. Raw frames are used so the tests see
//! every backend message; the message sequences are those of PostgreSQL 18.6.
use pgarbor::Database;
use pgarbor_wire::client::WireClient;
use pgarbor_wire::{Server, ServerConfig};

fn server() -> (Server, std::net::SocketAddr) {
    let db = Database::in_memory().expect("test database");
    let server = Server::start(db, ServerConfig::loopback("main")).expect("test server");
    let addr = server.tcp_addr().expect("TCP listener");
    (server, addr)
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend(((body.len() + 4) as u32).to_be_bytes());
    out.extend(body);
    out
}

fn query_frame(sql: &str) -> Vec<u8> {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    frame(b'Q', &body)
}

/// Backend messages up to and including ReadyForQuery.
fn read_cycle(client: &mut WireClient) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    while let Some((tag, body)) = client.read_message().expect("read") {
        let done = tag == b'Z';
        out.push((tag, body));
        if done {
            break;
        }
    }
    out
}

/// Overall format and the per-column format codes of a CopyInResponse / CopyOutResponse body.
fn copy_response(body: &[u8]) -> (u8, Vec<i16>) {
    let count = u16::from_be_bytes([body[1], body[2]]) as usize;
    let formats = (0..count).map(|i| i16::from_be_bytes([body[3 + 2 * i], body[4 + 2 * i]])).collect();
    (body[0], formats)
}

fn tags(messages: &[(u8, Vec<u8>)]) -> Vec<u8> {
    messages.iter().map(|(tag, _)| *tag).collect()
}

#[test]
fn copy_to_stdout_announces_the_columns_and_streams_rows_in_order() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    client.send_raw(&query_frame("copy (select 1 as a, 'x' as b) to stdout")).expect("send");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"HdcCZ".to_vec());
    assert_eq!(copy_response(&messages[0].1), (0, vec![0, 0]));
    assert_eq!(messages[1].1, b"1\tx\n".to_vec());
    assert_eq!(messages[3].1, b"COPY 1\0".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn binary_copy_to_stdout_sends_binary_format_codes() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    client.send_raw(&query_frame("copy (select 7 as a, 8 as b) to stdout (format binary)")).expect("send");
    let messages = read_cycle(&mut client);
    assert_eq!(copy_response(&messages[0].1), (1, vec![1, 1]));
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_from_stdin_reads_client_data_into_the_table() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table wire_copy_in (a int, b text)").expect("create");
    assert!(created.error.is_none(), "{:?}", created.error.as_ref().map(|e| e.get(b'M')));

    client.send_raw(&query_frame("copy wire_copy_in from stdin")).expect("send");
    let (tag, body) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    assert_eq!(copy_response(&body), (0, vec![0, 0]));
    client.send_raw(&frame(b'd', b"1\tone\n2\ttwo\n")).expect("data");
    client.send_raw(&frame(b'c', &[])).expect("done");

    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"CZ".to_vec());
    assert_eq!(messages[0].1, b"COPY 2\0".to_vec());

    let read = client.simple_query("select a, b from wire_copy_in order by a").expect("select");
    assert!(read.error.is_none());
    let rows = &read.results[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1][1].as_deref(), Some(&b"two"[..]));
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_in_a_multi_statement_string_follows_earlier_results() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    client.send_raw(&query_frame("select 1; copy (select 2) to stdout; select 3")).expect("send");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"TDCHdcCTDCZ".to_vec());
    assert_eq!(messages[4].1, b"2\n".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn failed_copy_from_stdin_reports_the_error_and_leaves_the_session_usable() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table wire_copy_fail (a int)").expect("create");
    assert!(created.error.is_none());

    for (reply, sqlstate) in [
        (frame(b'f', b"stop\0"), &b"57014"[..]),
        (frame(b'd', b"nope\n"), &b"22P02"[..]),
    ] {
        client.send_raw(&query_frame("copy wire_copy_fail from stdin")).expect("send");
        let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
        assert_eq!(tag, b'G');
        client.send_raw(&reply).expect("reply");
        client.send_raw(&frame(b'c', &[])).expect("done");
        let messages = read_cycle(&mut client);
        assert_eq!(tags(&messages), b"EZ".to_vec());
        assert!(messages[0].1.windows(sqlstate.len()).any(|w| w == sqlstate));
    }

    let read = client.simple_query("select count(*) from wire_copy_fail").expect("select");
    assert!(read.error.is_none());
    assert_eq!(read.results[0].rows[0][0].as_deref(), Some(&b"0"[..]));
    server.shutdown().expect("shutdown");
}

/// Field `code` of an ErrorResponse / NoticeResponse body.
fn field(body: &[u8], code: u8) -> Option<String> {
    let found = body.split(|b| *b == 0).find(|f| f.first() == Some(&code))?;
    Some(String::from_utf8_lossy(&found[1..]).into_owned())
}

fn connect(addr: std::net::SocketAddr) -> WireClient {
    WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect")
}

fn run(client: &mut WireClient, sql: &str) {
    let out = client.simple_query(sql).expect("query");
    assert!(out.error.is_none(), "{sql}: {:?}", out.error.as_ref().map(|e| e.get(b'M')));
}

/// Send `sql` and then `replies` without waiting, and read the answer.
fn exchange(client: &mut WireClient, sql: &str, replies: &[Vec<u8>]) -> Vec<(u8, Vec<u8>)> {
    let mut bytes = query_frame(sql);
    bytes.extend(replies.concat());
    client.send_raw(&bytes).expect("send");
    read_cycle(client)
}

/// Parse, Bind and Execute of the unnamed statement and portal.
fn extended(sql: &str) -> Vec<u8> {
    let mut parse = vec![0];
    parse.extend(sql.as_bytes());
    parse.extend([0, 0, 0]);
    [frame(b'P', &parse), frame(b'B', &[0; 8]), frame(b'E', &[0; 5])].concat()
}

fn data(bytes: &[u8]) -> Vec<u8> {
    frame(b'd', bytes)
}

fn done() -> Vec<u8> {
    frame(b'c', &[])
}

const NOISY: &str = "create function noisy(i int) returns int language plpgsql as \
    $$begin raise notice 'n%', i; return i; end$$";

fn binary_rows(rows: &[i32], tail: &[u8]) -> Vec<u8> {
    let mut out = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
    for row in rows {
        out.extend([0, 1, 0, 0, 0, 4]);
        out.extend(row.to_be_bytes());
    }
    out.extend(tail);
    out
}

#[test]
fn csv_and_binary_copy_from_stdin() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, "create table wire_formats (a int)");
    let csv = exchange(&mut client, "copy wire_formats from stdin (format csv, header)", &[data(b"a\n\"1\"\n"), data(b"2\n"), done()]);
    assert_eq!(tags(&csv), b"GCZ".to_vec());
    assert_eq!(csv[1].1, b"COPY 2\0".to_vec());
    let rows = binary_rows(&[3, 4], &[0xff, 0xff]);
    let (head, tail) = rows.split_at(25);
    let binary = exchange(&mut client, "copy wire_formats from stdin (format binary)", &[data(head), data(tail), done()]);
    assert_eq!(tags(&binary), b"GCZ".to_vec());
    assert_eq!(copy_response(&binary[0].1), (1, vec![1]));
    assert_eq!(binary[1].1, b"COPY 2\0".to_vec());
    let read = client.simple_query("select sum(a) from wire_formats").expect("select");
    assert_eq!(read.results[0].rows[0][0].as_deref(), Some(&b"10"[..]));
    server.shutdown().expect("shutdown");
}

#[test]
fn a_foreign_message_during_copy_from_stdin_ends_the_connection() {
    let (server, addr) = server();
    for in_extended in [false, true] {
        let mut client = connect(addr);
        run(&mut client, "create table if not exists wire_sync (a int)");
        let sql = "copy wire_sync from stdin";
        let mut bytes = if in_extended { extended(sql) } else { query_frame(sql) };
        bytes.extend([data(b"1\n"), query_frame("select 9")].concat());
        client.send_raw(&bytes).expect("send");
        let messages = read_cycle(&mut client);
        assert_eq!(tags(&messages), if in_extended { b"12GEE".to_vec() } else { b"GEE".to_vec() });
        let [.., (_, error), (_, fatal)] = messages.as_slice() else { panic!("two errors") };
        assert_eq!(field(error, b'S').as_deref(), Some("ERROR"));
        assert_eq!(field(error, b'M').as_deref(), Some("unexpected message type 0x51 during COPY from stdin"));
        assert_eq!(field(error, b'W').as_deref(), Some("COPY wire_sync, line 2"));
        assert_eq!(field(fatal, b'S').as_deref(), Some("FATAL"));
        assert_eq!(field(fatal, b'C').as_deref(), Some("08P01"));
        assert_eq!(
            field(fatal, b'M').as_deref(),
            Some("terminating connection because protocol synchronization was lost")
        );
    }
    server.shutdown().expect("shutdown");
}

#[test]
fn an_oversized_copy_fail_is_an_unusable_message() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, "create table wire_big (a int)");
    let mut reason = vec![b'x'; 20_000];
    reason.push(0);
    let messages = exchange(&mut client, "copy wire_big from stdin", &[frame(b'f', &reason)]);
    assert_eq!(tags(&messages), b"GEE".to_vec());
    assert_eq!(field(&messages[1].1, b'C').as_deref(), Some("08006"));
    assert_eq!(
        field(&messages[1].1, b'M').as_deref(),
        Some("unexpected EOF on client connection with an open transaction")
    );
    server.shutdown().expect("shutdown");
}

#[test]
fn the_copy_stream_is_read_to_its_end_after_the_data_ends() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, "create table wire_marker (a int)");
    let text = "copy wire_marker from stdin";
    let binary = "copy wire_marker from stdin (format binary)";
    let trailer = binary_rows(&[1], &[0xff, 0xff]);
    let fail = frame(b'f', b"late\0");

    // Text after the marker is ignored, but the client can still fail the COPY.
    assert_eq!(tags(&exchange(&mut client, text, &[data(b"1\n\\.\n"), data(b"junk\n"), done()])), b"GCZ".to_vec());
    for (sql, input, last, message) in [
        (text, data(b"1\n\\.\n"), fail.clone(), "COPY from stdin failed: late"),
        (binary, data(&trailer), fail, "COPY from stdin failed: late"),
        (binary, data(&trailer), data(b"x"), "received copy data after EOF marker"),
    ] {
        let messages = exchange(&mut client, sql, &[input, last, done()]);
        assert_eq!(tags(&messages), b"GEZ".to_vec(), "{message}");
        assert_eq!(field(&messages[1].1, b'M').as_deref(), Some(message));
        assert_eq!(field(&messages[1].1, b'W').as_deref(), Some("COPY wire_marker, line 2"));
    }
    // Binary input may also end without a trailer.
    let messages = exchange(&mut client, binary, &[data(&binary_rows(&[2], &[])), done()]);
    assert_eq!(messages[1].1, b"COPY 1\0".to_vec());
    let read = client.simple_query("select count(*) from wire_marker").expect("select");
    assert_eq!(read.results[0].rows[0][0].as_deref(), Some(&b"2"[..]));
    server.shutdown().expect("shutdown");
}

#[test]
fn notices_and_errors_keep_their_place_among_the_rows() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, NOISY);
    let rows = "copy (select noisy(i) from generate_series(1, 2) i) to stdout";
    let messages = exchange(&mut client, rows, &[]);
    assert_eq!(tags(&messages), b"HNdNdcCZ".to_vec());
    assert_eq!(field(&messages[3].1, b'M').as_deref(), Some("n2"));

    let failing = "copy (select noisy(i) / (2 - i) from generate_series(1, 2) i) to stdout";
    assert_eq!(tags(&exchange(&mut client, failing, &[])), b"HNdNEZ".to_vec());
    client.send_raw(&[extended(failing), frame(b'S', &[])].concat()).expect("send");
    assert_eq!(tags(&read_cycle(&mut client)), b"12HNdNEZ".to_vec());

    run(&mut client, "set client_min_messages = warning");
    assert_eq!(tags(&exchange(&mut client, rows, &[])), b"HddcCZ".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn notices_raised_for_an_input_row_name_that_row() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, NOISY);
    run(&mut client, "create table wire_rows (a int check (noisy(a) > 0))");
    let messages = exchange(
        &mut client,
        "copy wire_rows from stdin (on_error ignore, log_verbosity verbose)",
        &[data(b"1\nz\n"), done()],
    );
    assert_eq!(tags(&messages), b"GNNNCZ".to_vec());
    let context: Vec<Option<String>> = messages[1..4].iter().map(|(_, body)| field(body, b'W')).collect();
    assert_eq!(
        context,
        vec![
            Some("PL/pgSQL function noisy(integer) line 1 at RAISE\nCOPY wire_rows, line 1: \"1\"".to_string()),
            Some("COPY wire_rows".to_string()),
            None,
        ]
    );
    server.shutdown().expect("shutdown");
}

#[test]
fn a_failed_extended_message_sends_its_notices_first() {
    let (server, addr) = server();
    let mut client = connect(addr);
    let block = "do $$begin raise notice 'hi'; raise exception 'boom'; end$$";
    client.send_raw(&[extended(block), frame(b'S', &[])].concat()).expect("send");
    assert_eq!(tags(&read_cycle(&mut client)), b"12NEZ".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn extended_copy_from_stdin_ignores_sync_until_the_data_ends() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, "create table wire_ext (a int)");
    let sync = frame(b'S', &[]);
    let copy = extended("copy wire_ext from stdin");
    client.send_raw(&[copy.clone(), frame(b'f', b"why\0"), sync.clone()].concat()).expect("send");
    assert_eq!(tags(&read_cycle(&mut client)), b"12GEZ".to_vec());
    client.send_raw(&[copy, sync.clone(), data(b"4\n"), done(), sync].concat()).expect("send");
    assert_eq!(tags(&read_cycle(&mut client)), b"12GCZ".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn shutdown_ends_a_copy_that_waits_for_its_client() {
    let (server, addr) = server();
    let mut client = connect(addr);
    run(&mut client, "create table wire_wait (a int)");
    client.send_raw(&query_frame("copy wire_wait from stdin")).expect("send");
    let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    server.shutdown().expect("shutdown");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"E".to_vec());
    assert_eq!(field(&messages[0].1, b'C').as_deref(), Some("57P01"));
    assert_eq!(field(&messages[0].1, b'W').as_deref(), Some("COPY wire_wait, line 1"));
}
