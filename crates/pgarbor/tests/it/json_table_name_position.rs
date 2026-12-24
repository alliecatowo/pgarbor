//! A JSON_TABLE path name that repeats another name points at the name, also when it is a NESTED PATH's
//! (PostgreSQL 18 `transformJsonTableColumns`, `checkJsonTableName`).

use crate::support::session;
use pgarbor::Database;

#[test]
fn a_repeated_nested_path_name_points_at_the_name() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT * FROM JSON_TABLE(jsonb '[]', '$' AS a COLUMNS (c int, NESTED PATH '$' AS a COLUMNS (d int)))";
    let error = s.simple_query(sql).err().expect("duplicate path name");
    assert_eq!(error.message, "duplicate JSON_TABLE column or path name: a");
    assert_eq!(error.position, Some(sql.rfind(" AS a").expect("second name") as u32 + 5));
}
