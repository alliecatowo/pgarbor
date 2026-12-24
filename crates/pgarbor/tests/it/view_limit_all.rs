//! LIMIT ALL changes no row of a view, and still makes it one that cannot be written through.
use pgarbor::{Database, SessionOptions};

#[test]
fn a_view_with_limit_all_is_not_automatically_updatable() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(a int)").expect("table");
    let tails = ["LIMIT ALL", "LIMIT NULL", "FETCH FIRST NULL ROWS ONLY", "ORDER BY a LIMIT ALL"];
    for (i, tail) in tails.iter().enumerate() {
        s.simple_query(&format!("CREATE VIEW v{i} AS SELECT a FROM t {tail}")).expect(tail);
        let flags = format!(
            "SELECT is_updatable || ' ' || is_insertable_into FROM information_schema.views WHERE table_name = 'v{i}'"
        );
        let flags = format!("{:?}", s.simple_query(&flags).expect("flags"));
        assert!(flags.contains("\"NO NO\""), "{tail}: {flags}");
        let writes = [
            (format!("INSERT INTO v{i} VALUES (1)"), "insert into"),
            (format!("UPDATE v{i} SET a = 1"), "update"),
            (format!("DELETE FROM v{i}"), "delete from"),
        ];
        for (write, verb) in writes {
            let error = s.simple_query(&write).expect_err(&write);
            assert_eq!(error.sqlstate.code(), "55000", "{tail}: {write}");
            assert_eq!(error.message, format!("cannot {verb} view \"v{i}\""));
        }
    }
}
