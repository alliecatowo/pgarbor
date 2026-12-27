//! Connection, transaction-age and ACL functions answer from tracked state.

use pgarbor::{Database, SessionOptions};

#[test]
fn connection_addresses_come_from_the_session() {
    let db = Database::in_memory().unwrap();
    let options = SessionOptions {
        client_addr: Some("192.0.2.7".into()),
        client_port: Some(40000),
        server_addr: Some("192.0.2.1".into()),
        server_port: Some(5432),
        ..SessionOptions::default()
    };
    let mut session = db.session("main", options).unwrap();
    session
        .simple_query(
            "DO $$ BEGIN
               ASSERT inet_client_addr() = '192.0.2.7'::inet AND inet_client_port() = 40000;
               ASSERT inet_server_addr() = '192.0.2.1'::inet AND inet_server_port() = 5432;
               ASSERT age('1'::xid) = 2147483647 AND mxid_age('1'::xid) = 0;
               ASSERT pg_current_snapshot() IS NOT NULL;
               ASSERT pg_get_acl('pg_class'::regclass, 0, 0) IS NULL;
             END $$",
        )
        .unwrap();
}

#[test]
fn tablespace_size_refuses_what_it_cannot_show() {
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    let error = session.simple_query("SELECT pg_tablespace_size(999999)").unwrap_err();
    assert_eq!(error.sqlstate.code(), "42704");
    session.simple_query("SELECT 1 / (pg_tablespace_size('pg_global') > 0)::int").unwrap();
    session.simple_query("CREATE ROLE nobody_special; SET ROLE nobody_special").unwrap();
    let error = session.simple_query("SELECT pg_tablespace_size('pg_global')").unwrap_err();
    assert_eq!(error.sqlstate.code(), "42501");
}
