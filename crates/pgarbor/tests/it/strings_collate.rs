//! Collation errors and EXPLAIN collation text checked against PostgreSQL 18 (collate.sql and
//! collate.icu.utf8.sql): a repeated CREATE COLLATION option is reported at the repeat, a `*_pattern_ops`
//! index key may not use a nondeterministic collation, and a sort key shows a COLLATE that is not the
//! default of its type.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn repeated_collation_option_points_at_the_repeat() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let query = "CREATE COLLATION coll_dup_chk (LC_COLLATE = \"POSIX\", LC_COLLATE = \"NONSENSE\", LC_CTYPE = \"POSIX\")";
    let err = s.simple_query(query).unwrap_err();
    assert_eq!(err.message, "conflicting or redundant options");
    assert_eq!(err.position, query.find("LC_COLLATE = \"NONSENSE\"").map(|at| at as u32 + 1));
}

#[test]
fn pattern_ops_index_rejects_nondeterministic_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    execute(&mut s, "CREATE TABLE test3ci (x text COLLATE case_insensitive)");
    let err = s.simple_query("CREATE INDEX ON test3ci (x text_pattern_ops)").unwrap_err();
    assert_eq!(err.message, "nondeterministic collations are not supported for operator class \"text_pattern_ops\"");
    assert_eq!(err.sqlstate.code(), "0A000");
}
