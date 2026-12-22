//! LIKE, ILIKE, SIMILAR TO and regular expressions with a nondeterministic collation in a `COLLATE`
//! clause. Expected values were taken from PostgreSQL 18, except the 0A000 of the last test.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const COLLATIONS: &str = "
    CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
    CREATE COLLATION ip (provider = icu, locale = 'und-u-ka-shifted-ks-level1', deterministic = false)";

#[test]
fn like_honors_the_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, COLLATIONS);
    execute(&mut s, "CREATE TABLE t(a text, v varchar(5), n name); INSERT INTO t VALUES ('AbC', 'AbC', 'AbC'), (NULL, 'x', 'x')");
    let (yes, no) = (Datum::Bool(true), Datum::Bool(false));
    assert_eq!(
        rows(
            &mut s,
            "SELECT a LIKE 'abc' COLLATE ci, a COLLATE ci NOT LIKE 'abc', v LIKE ('a%' COLLATE ci), n LIKE 'abc' COLLATE ci, a LIKE 'abc' FROM t",
        ),
        vec![
            vec![yes.clone(), no.clone(), yes.clone(), yes.clone(), no.clone()],
            vec![Datum::Null, Datum::Null, no.clone(), no.clone(), Datum::Null],
        ]
    );
    assert_eq!(
        rows(&mut s, "SELECT 'A_C' LIKE 'a#_c' COLLATE ci ESCAPE '#', 'AbC' LIKE 'a#_c' COLLATE ci ESCAPE '#', '.foo.' ~~ 'f_o' COLLATE ip"),
        vec![vec![yes.clone(), no, yes]]
    );
}

#[test]
fn other_matching_is_rejected() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, COLLATIONS);
    for (sql, message) in [
        ("SELECT 'AbC' SIMILAR TO 'abc' COLLATE ci", "nondeterministic collations are not supported for regular expressions"),
        ("SELECT 'AbC' COLLATE ci !~* 'abc'", "nondeterministic collations are not supported for regular expressions"),
        ("SELECT 'AbC' NOT ILIKE 'abc' COLLATE ci", "nondeterministic collations are not supported for ILIKE"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", message), "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT NULL::text ~ 'a' COLLATE ci"), vec![vec![Datum::Null]]);
    let e = s.simple_query("SELECT 'a' COLLATE ci LIKE 'a' COLLATE ip").expect_err("two collations");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P21", "collation mismatch between explicit collations \"ci\" and \"ip\""));
}

#[test]
fn comparisons_do_not_pretend_to_use_the_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, COLLATIONS);
    for sql in ["SELECT 'AbC' = 'abc' COLLATE ci", "SELECT 'x' LIKE lower('X' COLLATE ci)"] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.detail.as_deref(), Some("pgarbor-unimplemented: SQL-14"), "{sql}");
    }
}
