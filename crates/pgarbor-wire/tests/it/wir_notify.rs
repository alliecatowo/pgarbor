//! A client that notifies itself has the notification before ReadyForQuery (WIR-15). The message sequences
//! are those of PostgreSQL 18.6.
use pgarbor::Database;
use pgarbor_wire::client::WireClient;
use pgarbor_wire::{Server, ServerConfig};

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend(((body.len() + 4) as u32).to_be_bytes());
    out.extend(body);
    out
}

/// The tags of the answer to `message`, up to ReadyForQuery.
fn cycle(client: &mut WireClient, message: &[u8]) -> String {
    client.send_raw(message).expect("send");
    let mut tags = String::new();
    while !tags.ends_with('Z') {
        let (tag, _) = client.read_message().expect("read").expect("a message before the end");
        tags.push(tag as char);
    }
    tags
}

#[test]
fn own_notifications_come_before_ready_for_query() {
    let db = Database::in_memory().expect("test database");
    let server = Server::start(db, ServerConfig::loopback("main")).expect("test server");
    let addr = server.tcp_addr().expect("TCP listener");
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    let query = |sql: &str| frame(b'Q', format!("{sql}\0").as_bytes());
    for (sql, tags) in [
        ("LISTEN a", "CZ"),
        ("NOTIFY a, 'x'", "CAZ"),
        ("BEGIN", "CZ"),
        ("NOTIFY a, 'y'", "CZ"),
        ("COMMIT", "CAZ"),
    ] {
        assert_eq!(cycle(&mut client, &query(sql)), tags, "{sql}");
    }
    let extended = [
        frame(b'P', b"\0NOTIFY a, 'z'\0\0\0"),
        frame(b'B', &[0; 8]),
        frame(b'E', &[0; 5]),
        frame(b'S', b""),
    ];
    assert_eq!(cycle(&mut client, &extended.concat()), "12CAZ");
    server.shutdown().expect("shutdown");
}
