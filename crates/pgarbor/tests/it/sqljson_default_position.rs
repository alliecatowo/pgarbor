//! The error position of a SQL/JSON DEFAULT that is not a constant, function or operator. PostgreSQL
//! reports a sub-select at its opening parenthesis (its SubLink location). Expectations recorded from PostgreSQL 18.6.
use crate::support::session;

use pgarbor::Database;

#[test]
fn default_sub_select_is_reported_at_its_open_parenthesis() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT JSON_QUERY('\"a\"', '$.a' RETURNING int DEFAULT (SELECT 1) ON ERROR)";
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!(
        (e.sqlstate.code(), e.message.as_str(), e.position),
        ("42804", "can only specify a constant, non-aggregate function, or operator expression for DEFAULT", Some(54)),
        "{sql}"
    );
}
