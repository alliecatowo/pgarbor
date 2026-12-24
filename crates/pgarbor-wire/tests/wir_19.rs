use std::net::TcpStream;
use std::time::Duration;

use pgarbor::Database;
use pgarbor_wire::client::WireClient;
use pgarbor_wire::{Server, ServerConfig};

fn server() -> (Server, std::net::SocketAddr) {
    let db = Database::in_memory().expect("test database");
    let server = Server::start(db, ServerConfig::loopback("main")).expect("test server");
    let addr = server.tcp_addr().expect("TCP listener");
    (server, addr)
}

#[test]
fn startup_reports_server_version_and_simple_query_works() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    assert_eq!(client.parameter_status("server_version"), Some("18.7"));
    let response = client.simple_query("select 1").expect("query");
    assert!(response.error.is_none());
    server.shutdown().expect("shutdown");
}

#[test]
fn extended_query_accepts_a_parameter() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let response = client.extended_query("select $1::int", &[Some("42")]).expect("query");
    assert!(response.error.is_none());
    server.shutdown().expect("shutdown");
}

#[test]
fn extended_protocol_recovers_after_an_error() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let failed = client.extended_query("select from", &[]).expect("error response");
    assert_eq!(failed.error.as_ref().map(|error| error.sqlstate()), Some("42601"));
    let next = client.extended_query("select $1::int", &[Some("7")]).expect("next query");
    assert!(next.error.is_none());
    assert_eq!(next.results[0].rows, vec![vec![Some(b"7".to_vec())]]);
    server.shutdown().expect("shutdown");
}

#[test]
fn cancel_interrupts_a_long_statement() {
    let (server, addr) = server();
    let client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let (pid, secret) = client.backend_key().expect("backend key");
    let secret = secret.to_vec();
    let query = std::thread::spawn(move || {
        let mut client = client;
        client.simple_query("select pg_sleep(30)")
    });
    std::thread::sleep(Duration::from_millis(100));

    use std::io::Write;
    let mut cancel = TcpStream::connect(addr).expect("cancel connection");
    cancel.write_all(&16u32.to_be_bytes()).expect("cancel length");
    cancel.write_all(&80_877_102u32.to_be_bytes()).expect("cancel code");
    cancel.write_all(&pid.to_be_bytes()).expect("backend pid");
    cancel.write_all(&secret).expect("cancel secret");
    let response = query.join().expect("query thread").expect("query response");
    assert_eq!(response.error.as_ref().map(|error| error.sqlstate()), Some("57014"));
    server.shutdown().expect("shutdown");
}

#[test]
fn ssl_request_is_refused_with_n() {
    let (_server, addr) = server();
    let mut socket = TcpStream::connect(addr).expect("connect");
    use std::io::{Read, Write};
    socket.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).expect("SSLRequest");
    let mut answer = [0];
    socket.read_exact(&mut answer).expect("SSL response");
    assert_eq!(answer, [b'N']);
}

#[test]
fn invalid_startup_sends_one_fatal_response_and_closes() {
    use std::io::Write;

    let (server, addr) = server();
    for (packet, sqlstate) in [
        (&b"\0\0\0\x03"[..], &b"C08P01"[..]),
        (&b"\0\0\0\x09\0\x03\0\0\0"[..], &b"C28000"[..]),
    ] {
        let mut socket = TcpStream::connect(addr).expect("connect");
        socket.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
        socket.write_all(packet).expect("send invalid startup packet");
        assert_one_fatal_and_eof(&mut socket, sqlstate);
    }
    WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("subsequent startup");
    server.shutdown().expect("shutdown");
}

fn assert_one_fatal_and_eof(socket: &mut TcpStream, sqlstate_field: &[u8]) {
    use std::io::Read;

    let mut response = Vec::new();
    socket.read_to_end(&mut response).expect("fatal response and EOF");
    assert_eq!(response[0], b'E');
    let length = u32::from_be_bytes(response[1..5].try_into().expect("error length"));
    assert_eq!(response.len(), 1 + length as usize);
    let fields = &response[5..];
    assert!(fields.split(|&byte| byte == 0).any(|field| field == b"SFATAL"));
    assert!(fields.split(|&byte| byte == 0).any(|field| field == sqlstate_field));
}

#[test]
fn password_policy_sends_one_fatal_when_role_has_no_password() {
    use std::io::{Read, Write};

    let db = Database::in_memory().expect("test database");
    let mut cfg = ServerConfig::loopback("main");
    cfg.auth = pgarbor_wire::AuthPolicy::Password;
    let server = Server::start(db, cfg).expect("test server");
    let mut socket = TcpStream::connect(server.tcp_addr().expect("TCP listener")).expect("connect");
    socket.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
    let startup = b"\0\x03\0\0user\0postgres\0database\0postgres\0\0";
    socket.write_all(&((startup.len() + 4) as u32).to_be_bytes()).expect("startup length");
    socket.write_all(startup).expect("startup message");
    let mut challenge = [0; 9];
    socket.read_exact(&mut challenge).expect("password challenge");
    assert_eq!(&challenge, b"R\0\0\0\x08\0\0\0\x03");
    socket.write_all(b"p\0\0\0\x0fdisposable\0").expect("password message");
    assert_one_fatal_and_eof(&mut socket, b"C28P01");
    server.shutdown().expect("shutdown");
}

#[test]
fn protocol_30_and_32_backend_keys_have_the_negotiated_lengths() {
    use std::io::{Read, Write};
    let (server, addr) = server();
    let client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("3.0 connect");
    assert_eq!(client.backend_key().map(|(_, key)| key.len()), Some(4));
    drop(client);

    let mut socket = TcpStream::connect(addr).expect("3.2 connect");
    let mut payload = Vec::from(196_610u32.to_be_bytes());
    // With no database parameter, startup defaults it to the user name.
    payload.extend_from_slice(b"user\0postgres\0client_encoding\0UTF8\0\0");
    let length = (payload.len() + 4) as u32;
    socket.write_all(&length.to_be_bytes()).expect("startup length");
    socket.write_all(&payload).expect("startup packet");
    let mut found_key_len = None;
    socket.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
    loop {
        let mut header = [0u8; 5];
        socket.read_exact(&mut header).expect("backend header");
        let body_len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize - 4;
        let mut body = vec![0u8; body_len];
        socket.read_exact(&mut body).expect("backend body");
        assert_ne!(header[0], b'E', "unexpected startup error: {body:?}");
        if header[0] == b'K' { found_key_len = Some(body.len().saturating_sub(4)); }
        if header[0] == b'Z' { break; }
    }
    assert_eq!(found_key_len, Some(32));
    server.shutdown().expect("shutdown");
}

#[test]
fn several_clients_connect_in_parallel() {
    let (server, addr) = server();
    let joins: Vec<_> = (0..8).map(|_| std::thread::spawn(move || {
        WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect")
    })).collect();
    for join in joins { drop(join.join().expect("client thread")); }
    server.shutdown().expect("shutdown");
}

#[test]
fn shutdown_unblocks_an_idle_client() {
    let (server, addr) = server();
    let _client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let started = std::time::Instant::now();
    server.shutdown().expect("shutdown");
    assert!(started.elapsed() < server.config().shutdown_grace + Duration::from_secs(2));
}

#[test]
fn server_url_encodes_credentials_and_brackets_ipv6() {
    let db = Database::in_memory().expect("test database");
    let cfg = ServerConfig::loopback("main").with_tcp("::1", 0);
    let server = Server::start(db, cfg).expect("test server");
    let url = server.url("a@b", "db/name");
    assert!(url.starts_with("postgres://a%40b@[::1]:"));
    assert!(url.contains("/db%2Fname?sslmode=disable"));
    server.shutdown().expect("shutdown");
}

#[test]
fn bind_failure_returns_error_without_stopping_existing_server() {
    let (server, addr) = server();
    let db = Database::in_memory().expect("test database");
    let cfg = ServerConfig::loopback("main").with_tcp(&addr.ip().to_string(), addr.port());
    let error = match Server::start(db, cfg) {
        Ok(unexpected) => {
            unexpected.shutdown().expect("stop unexpected server");
            panic!("the occupied port must fail");
        }
        Err(error) => error,
    };
    assert!(error.message.contains("address in use"));
    assert_eq!(server.tcp_addr(), Some(addr));
    server.shutdown().expect("shutdown");
}

#[cfg(unix)]
#[test]
fn shutdown_preserves_replacements_and_removes_owned_socket() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir_in("/tmp").expect("socket directory");
    let cfg = ServerConfig::loopback("main")
        .with_unix(dir.path(), 65431)
        .with_unix(dir.path(), 65432)
        .with_unix(dir.path(), 65433);
    let db = Database::in_memory().expect("test database");
    let server = Server::start(db, cfg).expect("test server");
    let paths = server.unix_paths();
    std::fs::remove_file(&paths[0]).expect("unlink first socket");
    std::fs::write(&paths[0], b"keep").expect("write replacement");
    std::fs::remove_file(&paths[1]).expect("unlink second socket");
    let _replacement = UnixListener::bind(&paths[1]).expect("replacement socket");
    server.shutdown().expect("shutdown");
    assert_eq!(std::fs::read(&paths[0]).expect("replacement file"), b"keep");
    assert!(paths[1].exists(), "replacement socket was removed");
    assert!(!paths[2].exists(), "original socket was not cleaned up");
}

#[test]
fn listener_stays_on_its_branch_through_rename_and_name_reuse() {
    let db = Database::in_memory().expect("test database");
    let run = |branch: &str, sql: &str| {
        let mut session = db.session(branch, Default::default()).expect("session");
        session.simple_query(sql).expect("query");
        session.close();
    };
    run("main", "create table marker (v int)");
    db.create_branch("feature", "main").expect("branch");
    run("feature", "insert into marker values (1)");
    let server = Server::start(db.clone(), ServerConfig::loopback("feature")).expect("test server");
    let addr = server.tcp_addr().expect("TCP listener");
    let connect = || WireClient::connect_tcp(addr, "postgres", "postgres", None);
    let marker = |client: &mut WireClient| {
        let response = client.simple_query("select v from marker order by v").expect("query");
        assert!(response.error.is_none());
        response.results[0].rows.clone()
    };
    let mut first = connect().expect("connect");

    db.rename_branch("feature", "old").expect("rename");
    db.create_branch("feature", "main").expect("new branch");
    run("feature", "insert into marker values (2)");

    for sql in ["begin", "insert into marker values (3)", "commit"] {
        assert!(first.simple_query(sql).expect("query").error.is_none(), "{sql}");
    }
    let mut second = connect().expect("connect after rename");
    let expected = vec![vec![Some(b"1".to_vec())], vec![Some(b"3".to_vec())]];
    assert_eq!(marker(&mut second), expected);

    drop((first, second));
    db.delete_branch("old", true).expect("delete");
    assert!(connect().is_err(), "a deleted branch must not be replaced by its name's new owner");
    server.shutdown().expect("shutdown");
}

/// PostgreSQL 18.6 ends a backend that `pg_terminate_backend` signals while its client does not read,
/// and with it the locks of the running statement (`ProcessClientWriteInterrupt`).
#[test]
fn terminate_ends_a_statement_blocked_on_a_client_that_does_not_read() {
    let (server, addr) = server();
    let mut admin = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let made = admin.simple_query("create table bb as select repeat('x', 200) v from generate_series(1, 100000)");
    assert!(made.expect("create").error.is_none());
    let mut stuck = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let (pid, _) = stuck.backend_key().expect("backend key");
    let sql = b"select * from bb for update\0";
    let mut query = vec![b'Q'];
    query.extend((sql.len() as u32 + 4).to_be_bytes());
    query.extend(sql);
    stuck.send_raw(&query).expect("send");
    std::thread::sleep(Duration::from_secs(2));
    let killed = admin.simple_query(&format!("select pg_terminate_backend({pid})")).expect("terminate");
    assert!(killed.error.is_none());
    let altered = admin.simple_query("set lock_timeout = '20s'; alter table bb add column n int").expect("alter");
    assert_eq!(altered.error.as_ref().map(|error| error.sqlstate()), None);
    server.shutdown().expect("shutdown");
}

/// The message tags of one simple query, with a run of DataRows as its length.
fn shape(client: &mut WireClient, sql: &str) -> String {
    let mut query = vec![b'Q'];
    query.extend((sql.len() as u32 + 5).to_be_bytes());
    query.extend(sql.as_bytes());
    query.push(0);
    client.send_raw(&query).expect("send");
    let (mut out, mut rows) = (String::new(), 0);
    while let Some((tag, _)) = client.read_message().expect("read") {
        if tag == b'D' {
            rows += 1;
            continue;
        }
        if rows > 0 {
            out.push_str(&format!("{rows}D "));
            rows = 0;
        }
        out.push(tag as char);
        out.push(' ');
        if tag == b'Z' {
            break;
        }
    }
    out.trim_end().to_string()
}

/// PostgreSQL 18.6 sends each notice just before the row whose computation raised it.
#[test]
fn a_notice_is_sent_in_its_place_among_the_rows() {
    let (server, addr) = server();
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let made = client.simple_query(
        "create function nf(i int) returns int language plpgsql as \
         $$begin if i in (1,300,600) then raise notice 'n %', i; end if; return i; end$$",
    );
    assert!(made.expect("create").error.is_none());
    let long = shape(&mut client, "select nf(i) from generate_series(1,1000) i");
    assert_eq!(long, "T N 299D N 300D N 401D C Z");
    let short = shape(&mut client, "select nf(i) from generate_series(299,301) i");
    assert_eq!(short, "T 1D N 2D C Z");
    let none = shape(&mut client, "select 1 from generate_series(1,1) i where nf(i) = 0");
    assert_eq!(none, "T N C Z");
    server.shutdown().expect("shutdown");
}
