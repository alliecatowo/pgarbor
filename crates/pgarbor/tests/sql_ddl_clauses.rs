//! DDL clauses that the parser carries to the binder through markers.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn type_change_collation_with_using_and_promoted_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE text COLLATE \"C\" USING a::text || 'x', ADD c int");
    assert_eq!(rows(&mut s, "SELECT a FROM t"), vec![vec![Datum::Text("1x".into())]]);

    execute(&mut s, "CREATE UNIQUE INDEX t_b ON t (b)");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT t_key UNIQUE USING INDEX t_b");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_constraint WHERE conname = 't_key' AND conindid = 't_key'::regclass"),
        vec![vec![Datum::Int8(1)]]
    );
}
