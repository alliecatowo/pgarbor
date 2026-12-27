//! REASSIGN OWNED as PostgreSQL 18.7 checks it. Every expected message is what the 18.7 server says.
use crate::support;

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

/// As for ALTER STATISTICS ... OWNER TO: the new owner needs CREATE on the schema of the object.
#[test]
fn reassign_owned_needs_create_on_the_schema_of_a_statistics_object() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE old; CREATE ROLE new; CREATE ROLE cur; GRANT old, new TO cur");
    execute(&mut s, "CREATE SCHEMA s; GRANT USAGE ON SCHEMA s TO old, new, cur");
    execute(&mut s, "CREATE TABLE s.t(a int, b int); CREATE STATISTICS s.x ON a, b FROM s.t");
    execute(&mut s, "ALTER STATISTICS s.x OWNER TO old; SET ROLE cur");
    let owner = "SELECT stxowner::regrole::text FROM pg_statistic_ext WHERE stxname = 'x'";
    check(&mut s, &[("REASSIGN OWNED BY old TO new", "42501 permission denied for schema s"), (owner, "old")]);
    execute(&mut s, "RESET ROLE; GRANT CREATE ON SCHEMA s TO new; SET ROLE cur");
    check(&mut s, &[("REASSIGN OWNED BY old TO new", ""), (owner, "new")]);
}
