//! A value passed through unchanged keeps the method it is compressed with. Values are PostgreSQL 18.6's.

use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows, session};

fn method(s: &mut pgarbor::Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().flatten().collect()
}

#[test]
fn passed_through_values_keep_their_method() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (f1 text COMPRESSION lz4); INSERT INTO l VALUES (repeat('1234567890', 1004))");
    for persistence in ["", "TEMP"] {
        execute(&mut s, &format!("CREATE {persistence} TABLE a (f1 text COMPRESSION pglz)"));
        let check = |s: &mut pgarbor::Session, how: &str, expected: &str| {
            assert_eq!(method(s, "SELECT pg_column_compression(f1) FROM a"), [Datum::Text(expected.into())], "{persistence} {how}");
            execute(s, "TRUNCATE a");
        };
        execute(&mut s, "INSERT INTO a SELECT * FROM l");
        check(&mut s, "insert", "lz4");
        execute(&mut s, "INSERT INTO a SELECT f1 FROM (SELECT f1 FROM l OFFSET 0) sub");
        check(&mut s, "sub-query", "lz4");
        execute(&mut s, "INSERT INTO a SELECT f1 || '' FROM l");
        check(&mut s, "computed", "pglz");
        execute(&mut s, "INSERT INTO a VALUES ('x'); UPDATE a SET f1 = l.f1 FROM l");
        check(&mut s, "update from", "lz4");
        execute(&mut s, "DROP TABLE a");
    }
    execute(&mut s, "CREATE MATERIALIZED VIEW m AS SELECT * FROM l; REFRESH MATERIALIZED VIEW m");
    execute(&mut s, "CREATE TABLE c AS SELECT * FROM l");
    for table in ["m", "c"] {
        let sql = format!("SELECT pg_column_compression(f1) FROM {table}");
        assert_eq!(method(&mut s, &sql), [Datum::Text("lz4".into())], "{table}");
    }
}
