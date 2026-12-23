//! What is constant in an index expression or predicate is evaluated when the index is created.
use pgarbor::{Database, SessionOptions};

#[test]
fn create_index_evaluates_constant_parts_without_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(id int); CREATE FUNCTION boom() RETURNS bool IMMUTABLE LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$",
    )
    .expect("setup");
    let cases = [
        ("CREATE INDEX ON t(id) WHERE boom()", "P0001"),
        ("CREATE INDEX ON t(id) WHERE id > 1/0", "22012"),
        ("CREATE INDEX ON t((CASE WHEN id > 0 THEN 1/0 ELSE 1 END))", "22012"),
    ];
    for (sql, state) in cases {
        let error = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql} passed"));
        assert_eq!(error.sqlstate.code(), state, "{sql}");
    }
    s.simple_query("CREATE INDEX ON t((CASE WHEN false THEN 1/0 ELSE id END))").expect("an arm that is never reached");
}
