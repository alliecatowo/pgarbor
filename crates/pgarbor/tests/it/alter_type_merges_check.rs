//! `ALTER COLUMN TYPE` adds the column's CHECK constraints again and merges a child's own copy once more, with
//! PostgreSQL 18.6's NOTICE.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn retyping_the_column_reports_the_merge_again() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c1 (a float CHECK (a > 0), b float)");
    execute(&mut s, "CREATE TABLE c2 () INHERITS (c1)");
    execute(&mut s, "ALTER TABLE c2 ADD CONSTRAINT bm CHECK (b > 1)");
    execute(&mut s, "ALTER TABLE c1 ADD CONSTRAINT bm CHECK (b > 1)");
    let notices = |s: &mut _, sql: &str| -> Vec<String> {
        let out = pgarbor::Session::simple_query(s, sql).expect("alter");
        out.iter().flat_map(|o| o.notices.iter()).map(|n| n.message.clone()).collect()
    };
    assert_eq!(notices(&mut s, "ALTER TABLE c1 ALTER COLUMN b TYPE int"), ["merging constraint \"bm\" with inherited definition"]);
    assert!(notices(&mut s, "ALTER TABLE c1 ALTER COLUMN a TYPE numeric").is_empty());
}
