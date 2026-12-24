//! The cursor of an error about an `ARRAY[..]` value points at its keyword, the outer one when nested.

use crate::support::session;
use pgarbor::Database;

#[test]
fn nested_array_errors_point_at_the_outer_array() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    crate::support::execute(&mut s, "CREATE TABLE t (a text)");
    let sql = "INSERT INTO t VALUES (array[array[42]])";
    let error = s.simple_query(sql).err().expect("type mismatch");
    assert_eq!(error.position, Some(sql.find("array").expect("keyword") as u32 + 1));
}
