//! COPY over the wire (lease WIR-13). The COPY response announces the real overall format and column
//! count, data moves in order, and COPY inside a multi-statement string is refused with 0A000 before
//! anything runs. Raw frames are used so the tests see every backend message.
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
    for sql in ["select 1; copy (select 2) to stdout; select 3", "select 1; copy/* comment */ (select 2) to stdout; select 3"] {
        client.send_raw(&query_frame(sql)).expect("send");
        let messages = read_cycle(&mut client);
        assert_eq!(tags(&messages), b"TDCHdcCTDCZ".to_vec());
        assert_eq!(messages[4].1, b"2\n".to_vec());
    }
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

#[test]
fn rejected_multi_statement_copy_aborts_explicit_transaction() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    client.simple_query("create table t (v int)").expect("create");
    assert_eq!(client.simple_query("begin; insert into t values (1)").expect("begin").status, b'T');
    let rejected = client.simple_query("insert into t values (2); copy/* comment */ absent_copy_source to stdout").expect("query");
    assert_eq!(rejected.error.as_ref().expect("error").sqlstate(), "42P01");
    assert_eq!(rejected.results.len(), 1);
    assert_eq!(rejected.status, b'E');
    let failed = client.simple_query("select 1").expect("query");
    assert_eq!(failed.error.as_ref().expect("error").sqlstate(), "25P02");
    client.simple_query("commit").expect("rollback");
    let rows = client.simple_query("select v from t").expect("select");
    assert!(rows.results[0].rows.is_empty());
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_skips_routed_rows_suppressed_by_leaf_trigger() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table p(a int) partition by range(a);
        create table leaf partition of p for values from (0) to (10);
        create function keep() returns trigger language plpgsql as $$
          begin if new.a = 1 then return null; end if; return new; end $$;
        create trigger z before insert on leaf for each row execute function keep()").expect("create");
    assert!(created.error.is_none(), "{:?}", created.error);

    client.send_raw(&query_frame("copy p from stdin")).expect("send");
    let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    client.send_raw(&frame(b'd', b"1\n2\n")).expect("data");
    client.send_raw(&frame(b'c', &[])).expect("done");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"CZ".to_vec());
    assert_eq!(messages[0].1, b"COPY 1\0".to_vec());
    let read = client.simple_query("select a from p order by a").expect("select");
    assert_eq!(read.results[0].rows[0][0].as_deref(), Some(&b"2"[..]));
    assert_eq!(read.results[0].rows.len(), 1);
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_ignore_preserves_domain_check_expression_errors() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create domain danger as int check(1/value > 0);
        create table d(a danger)").expect("create");
    assert!(created.error.is_none());
    client.send_raw(&query_frame("copy d from stdin (on_error ignore)")).expect("query");
    let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    client.send_raw(&frame(b'd', b"0\n")).expect("data");
    client.send_raw(&frame(b'c', &[])).expect("done");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"EZ".to_vec());
    assert!(messages[0].1.windows(5).any(|w| w == b"22012"));
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_header_match_does_not_apply_force_null() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table h(id text)").expect("create");
    assert!(created.error.is_none());
    client.send_raw(&query_frame("copy h from stdin (format csv, header match, null 'id', force_null (id))")).expect("query");
    let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    client.send_raw(&frame(b'd', b"\"id\"\nfoo\n")).expect("data");
    client.send_raw(&frame(b'c', &[])).expect("done");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"CZ".to_vec());
    assert_eq!(messages[0].1, b"COPY 1\0".to_vec());
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_query_rule_requires_original_relation_privileges() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table t(a int); create table base(a int);
        create rule i as on insert to t do instead insert into base values (new.a) returning a;
        create role caller; grant insert, select on base to caller; set role caller").expect("create");
    assert!(created.error.is_none(), "{:?}", created.error);
    client.send_raw(&query_frame("copy (insert into t values(1) returning a) to stdout")).expect("query");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"EZ".to_vec());
    assert!(messages[0].1.windows(5).any(|w| w == b"42501"));
    server.shutdown().expect("shutdown");
}

#[test]
fn copy_generates_tableoid_of_storage_partition() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let created = client.simple_query("create table p(a int, gen oid generated always as (tableoid) stored) partition by range(a);
        create table p1 partition of p for values from (0) to (10)").expect("create");
    assert!(created.error.is_none());
    client.send_raw(&query_frame("copy p(a) from stdin")).expect("query");
    let (tag, _) = client.read_message().expect("read").expect("CopyInResponse");
    assert_eq!(tag, b'G');
    client.send_raw(&frame(b'd', b"3\n")).expect("data");
    client.send_raw(&frame(b'c', &[])).expect("done");
    let messages = read_cycle(&mut client);
    assert_eq!(tags(&messages), b"CZ".to_vec());
    let read = client.simple_query("select gen=tableoid from p").expect("select");
    assert_eq!(read.results[0].rows[0][0].as_deref(), Some(&b"t"[..]));
    server.shutdown().expect("shutdown");
}
