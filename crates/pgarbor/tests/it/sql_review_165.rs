use pgarbor::Database;
use crate::support::{execute, rows, session};

#[test]
fn prepared_statement_names_are_not_keyword_calls() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE nullif(int) AS SELECT $1");
    assert_eq!(rows(&mut s, "EXECUTE nullif(3)").len(), 1);
    assert!(!rows(&mut s, "EXPLAIN EXECUTE nullif(3)").is_empty());
    execute(&mut s, "DEALLOCATE nullif; PREPARE nullif(int, int, int) AS SELECT $3");
    for sql in [
        "PREPARE coalesce() AS SELECT 1",
        "PREPARE coalesce(int) AS SELECT NULLIF(1)",
        "PREPARE p AS SELECT NULLIF(1)",
        "EXPLAIN EXECUTE p(NULLIF(1))",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
    }
}
