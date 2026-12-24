//! REASSIGN OWNED as PostgreSQL 18.7 checks it. Every expected message is what the 18.7 server says.
mod support;

use pgarbor::Database;
use support::{execute, seen, session};

/// Each statement and what it shows.
fn check(s: &mut pgarbor::Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

/// CVE-2026-120146: REASSIGN OWNED needs what ALTER ... OWNER TO needs of the new owner.
#[test]
fn reassign_owned_needs_set_role_on_the_new_owner() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; CREATE ROLE b; CREATE ROLE c");
    execute(&mut s, "GRANT b TO a WITH INHERIT TRUE, SET FALSE; GRANT c TO a WITH INHERIT FALSE, SET TRUE");
    execute(&mut s, "GRANT CREATE ON SCHEMA public TO PUBLIC; SET ROLE a; CREATE TABLE t(i int)");
    check(
        &mut s,
        &[
            ("REASSIGN OWNED BY a TO b", "42501 must be able to SET ROLE \"b\""),
            ("REASSIGN OWNED BY a TO c", ""),
            ("SELECT tableowner::text FROM pg_tables WHERE tablename = 't'", "c"),
        ],
    );
}
