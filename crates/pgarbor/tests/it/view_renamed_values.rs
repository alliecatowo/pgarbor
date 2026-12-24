//! A stored VALUES list whose columns have other names than its own prints as a select over it.
use pgarbor::{Database, SessionOptions};

#[test]
fn renamed_values_views_print_as_postgresql_prints_them() {
    let db = Database::in_memory().expect("database");
    let mut session = db.session("main", SessionOptions::default()).expect("session");
    session
        .simple_query("CREATE VIEW a AS VALUES (1,2); ALTER VIEW a RENAME COLUMN column2 TO q2; CREATE VIEW b(x) AS VALUES (1,2)")
        .expect("setup");
    for (view, columns) in [("a", "SELECT column1,\\n    column2 AS q2"), ("b", "SELECT column1 AS x,\\n    column2")] {
        let rows = format!("{:?}", session.simple_query(&format!("SELECT pg_get_viewdef('{view}')")).expect("definition"));
        let expected = format!(" {columns}\\n   FROM (VALUES (1,2)) \\\"*VALUES*\\\";");
        assert!(rows.contains(&expected), "{view}: {rows}");
    }
}
