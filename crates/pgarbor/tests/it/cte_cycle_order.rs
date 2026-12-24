//! A CTE with a SEARCH or CYCLE clause and no RECURSIVE: PostgreSQL 18.6 analyzes the body first, so a self
//! reference is an unknown relation before the clause is refused.
use crate::support::session;
use pgarbor::Database;

#[test]
fn a_non_recursive_self_reference_is_unknown_before_the_clause_is_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let err = s
        .simple_query("WITH r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SET ord SELECT * FROM r")
        .expect_err("self reference");
    assert_eq!(err.message, "relation \"r\" does not exist");
    let err = s.simple_query("WITH r AS (SELECT 1 AS n) SEARCH DEPTH FIRST BY n SET ord SELECT * FROM r").expect_err("clause");
    assert_eq!(err.message, "WITH query is not recursive");
}
