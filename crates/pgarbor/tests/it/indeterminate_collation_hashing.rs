//! An `IN` that PostgreSQL 18.6 hashes reports the missing collation as "string hashing", one it cannot
//! hash (`<> ALL`) as "string comparison".

use crate::support::session;
use pgarbor::Database;

#[test]
fn hashed_sublinks_report_string_hashing() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t (x text COLLATE \"C\", y text COLLATE \"POSIX\"); INSERT INTO t VALUES ('a', 'b')")
        .expect("schema");
    for (query, operation) in [
        ("SELECT * FROM t WHERE x IN (SELECT y FROM t)", "hashing"),
        ("SELECT * FROM t WHERE x NOT IN (SELECT y FROM t)", "hashing"),
        ("SELECT * FROM t WHERE (x, y) NOT IN (SELECT y, x FROM t)", "hashing"),
        ("SELECT * FROM t WHERE x <> ALL (SELECT y FROM t)", "comparison"),
    ] {
        let error = s.simple_query(query).expect_err(query);
        assert_eq!(error.message, format!("could not determine which collation to use for string {operation}"), "{query}");
    }
}
