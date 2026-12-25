//! Replication origins (PostgreSQL `replication/logical/origin.c`).
use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;

fn value(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql)[0][0].clone()
}

#[test]
fn an_origin_is_a_catalog_row_and_its_progress_outlives_rollback_and_reopen() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("a.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "BEGIN");
        execute(&mut s, "SELECT pg_replication_origin_create('gone')");
        execute(&mut s, "ROLLBACK");
        assert_eq!(value(&mut s, "SELECT pg_replication_origin_oid('gone')"), Datum::Null);
        assert_eq!(value(&mut s, "SELECT pg_replication_origin_create('up')"), Datum::Oid(1));
        assert!(s.simple_query("SELECT pg_replication_origin_create('up')").is_err());
        assert_eq!(value(&mut s, "SELECT pg_replication_origin_progress('up', false)"), Datum::Null);
        execute(&mut s, "BEGIN");
        execute(&mut s, "SELECT pg_replication_origin_advance('up', '0/10')");
        execute(&mut s, "ROLLBACK");
        assert_eq!(value(&mut s, "SELECT pg_replication_origin_progress('up', false)::text"), Datum::text("0/10"));

        let mut other = session(&db, "main");
        execute(&mut s, "SELECT pg_replication_origin_session_setup('up')");
        for refused in ["pg_replication_origin_session_setup('up')", "pg_replication_origin_drop('up')"] {
            let e = other.simple_query(&format!("SELECT {refused}")).expect_err(refused);
            assert_eq!(e.sqlstate.code(), "55006", "{}", e.message);
        }
        execute(&mut s, "CREATE TABLE t (a int)");
        for (lsn, end) in [("0/20", "COMMIT"), ("0/30", "ROLLBACK")] {
            execute(&mut s, "BEGIN");
            execute(&mut s, &format!("SELECT pg_replication_origin_xact_setup('{lsn}', now())"));
            execute(&mut s, "INSERT INTO t VALUES (1)");
            execute(&mut s, end);
        }
        assert_eq!(value(&mut s, "SELECT pg_replication_origin_session_progress(true)::text"), Datum::text("0/20"));
    }
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT local_id, external_id, remote_lsn::text FROM pg_replication_origin_status"),
        vec![vec![Datum::Oid(1), Datum::text("up"), Datum::text("0/20")]]
    );
    execute(&mut s, "SELECT pg_replication_origin_drop('up')");
    assert_eq!(value(&mut s, "SELECT count(*) FROM pg_replication_origin"), Datum::Int8(0));
}
