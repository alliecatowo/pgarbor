//! dblink against this server itself: what PostgreSQL 18.7 returns for the same statements.
use pgarbor::Database;
use pgarbor_wire::client::{QueryResponse, WireClient};
use pgarbor_wire::{Server, ServerConfig};

fn run(client: &mut WireClient, sql: &str) -> QueryResponse {
    client.simple_query(sql).expect(sql)
}

fn value(client: &mut WireClient, sql: &str) -> String {
    let response = run(client, sql);
    if let Some(error) = &response.error {
        return format!("error {} {}", error.sqlstate(), error.message());
    }
    let cell = response.results.last().and_then(|r| r.rows.first()).and_then(|row| row.first().cloned()).flatten();
    String::from_utf8(cell.unwrap_or_default()).expect("utf-8")
}

#[test]
fn dblink_reads_writes_and_keeps_named_connections() {
    let server = Server::start(Database::in_memory().expect("database"), ServerConfig::loopback("main")).expect("server");
    let addr = server.tcp_addr().expect("TCP listener");
    let mut c = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("connect");
    for sql in ["CREATE EXTENSION dblink", "CREATE TABLE t (a int PRIMARY KEY, b text)"] {
        assert!(run(&mut c, sql).error.is_none(), "{sql}");
    }
    // No port and no host: this server, as for PostgreSQL's own libpq.
    assert_eq!(value(&mut c, "SELECT dblink_connect('c', 'dbname=postgres')"), "OK");
    assert_eq!(value(&mut c, "SELECT dblink_exec('c', 'INSERT INTO t VALUES (1, ''x''), (2, NULL)')"), "INSERT 0 2");
    let read = "SELECT string_agg(a || ':' || coalesce(b, '-'), ',' ORDER BY a) FROM dblink('c', 'SELECT * FROM t') AS r(a int, b text)";
    assert_eq!(value(&mut c, read), "1:x,2:-");
    assert_eq!(value(&mut c, "SELECT dblink_open('c', 'cur', 'SELECT a FROM t ORDER BY a')"), "OK");
    assert_eq!(value(&mut c, "SELECT a FROM dblink_fetch('c', 'cur', 1) AS r(a int)"), "1");
    assert_eq!(value(&mut c, "SELECT a FROM dblink_fetch('c', 'cur', 1) AS r(a int)"), "2");
    assert_eq!(value(&mut c, "SELECT dblink_close('c', 'cur')"), "OK");
    assert_eq!(value(&mut c, "SELECT dblink_send_query('c', 'SELECT 7')"), "1");
    assert_eq!(value(&mut c, "SELECT a FROM dblink_get_result('c') AS r(a int)"), "7");
    assert_eq!(value(&mut c, "SELECT dblink_exec('c', 'nonsense', false)"), "ERROR");
    assert_eq!(
        value(&mut c, "SELECT * FROM dblink('c', 'SELECT 1, 2') AS r(a int)"),
        "error 42804 remote query result rowtype does not match the specified FROM clause rowtype"
    );
    assert_eq!(value(&mut c, "SELECT dblink_connect('c', 'dbname=postgres')"), "error 42710 duplicate connection name");
    assert_eq!(value(&mut c, "SELECT dblink_get_connections()"), "{c}");
    assert_eq!(value(&mut c, "SELECT dblink_disconnect('c')"), "OK");
    assert_eq!(value(&mut c, "SELECT dblink_disconnect('c')"), "error 08003 connection \"c\" not available");
    // A wait for the other server ends at statement_timeout.
    assert!(run(&mut c, "SET statement_timeout = 300").error.is_none());
    assert_eq!(
        value(&mut c, "SELECT * FROM dblink('dbname=postgres', 'SELECT pg_sleep(30)::text') AS r(a text)"),
        "error 57014 canceling statement due to statement timeout"
    );
    assert!(run(&mut c, "RESET statement_timeout").error.is_none());
    // A role that is not a superuser must give a password, and the server must have asked for it: by
    // SCRAM-SHA-256 and by md5, for roles whose passwords are stored so.
    for sql in [
        "CREATE ROLE u LOGIN PASSWORD 'sesame'",
        "SET password_encryption = 'md5'",
        "CREATE ROLE m LOGIN PASSWORD 'sesame'",
        "SET ROLE u",
    ] {
        assert!(run(&mut c, sql).error.is_none(), "{sql}");
    }
    assert_eq!(
        value(&mut c, "SELECT dblink_connect('dbname=postgres user=postgres')"),
        "error 2F003 password or GSSAPI delegated credentials required"
    );
    for user in ["u", "m"] {
        let ok = format!("SELECT * FROM dblink('dbname=postgres user={user} password=sesame', 'SELECT current_user::text') AS r(n text)");
        assert_eq!(value(&mut c, &ok), user);
        let wrong = format!("SELECT dblink_connect('dbname=postgres user={user} password=wrong')");
        assert_eq!(value(&mut c, &wrong), "error 08001 could not establish connection");
    }
    server.shutdown().expect("shutdown");
}
