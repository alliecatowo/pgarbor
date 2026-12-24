//! Joins that may be left out of a plan, and those that may not.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_self_join_across_an_outer_join_keeps_every_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(id int PRIMARY KEY, v int)", "INSERT INTO t VALUES (1, 10), (2, 20), (3, null)",
        "CREATE TABLE c(v int)", "INSERT INTO c VALUES (10), (99)",
    ] {
        execute(&mut s, sql);
    }
    for from in [
        "(t a LEFT JOIN c ON a.v = c.v), t b WHERE a.id = b.id",
        "t a LEFT JOIN c ON a.v = c.v JOIN t b ON a.id = b.id LEFT JOIN c c2 ON c2.v = b.v",
        "t a, t b LEFT JOIN c ON b.v = c.v WHERE a.id = b.id",
        "t a LEFT JOIN c ON a.v = c.v WHERE EXISTS (SELECT 1 FROM t b WHERE b.id = a.id)",
    ] {
        assert_eq!(seen(&mut s, &format!("SELECT count(*) FROM {from}")), "3", "{from}");
    }
}

#[test]
fn what_is_unique_under_one_collation_need_not_be_under_another() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        "CREATE TABLE m(x text COLLATE ci)", "CREATE UNIQUE INDEX ON m(x COLLATE \"C\")", "INSERT INTO m VALUES ('a'), ('A')",
        "CREATE TABLE vv(x text)", "INSERT INTO vv VALUES ('a')",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT count(*) FROM vv LEFT JOIN m ON m.x = vv.x"), "2");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM vv JOIN m ON m.x = vv.x"), "2");
    let distinct = "SELECT count(*) FROM vv LEFT JOIN (SELECT DISTINCT x COLLATE \"C\" AS x FROM m) s ON s.x = vv.x COLLATE ci";
    assert_eq!(seen(&mut s, distinct), "2");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM m a, m b WHERE a.x = b.x"), "4");
}

fn refused(tables: &[&str], cases: &[(&str, &str, &str)]) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for table in tables {
        execute(&mut s, &format!("CREATE TABLE {table} (a int)"));
    }
    for (from, state, message) in cases {
        let e = s.simple_query(&format!("SELECT * FROM {from}")).expect_err(from);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (*state, *message), "{from}");
    }
}

#[test]
fn a_table_named_twice_is_refused_across_parenthesized_joins() {
    let cases = [
        ("(t1 JOIN t2 ON true), t2", "t2"),
        ("t2, (t1 JOIN t2 ON true)", "t2"),
        ("(t1 NATURAL JOIN t2) NATURAL JOIN (t3 NATURAL JOIN t2)", "t2"),
        ("t1 JOIN (t2 JOIN t3 USING (a)) ON true, t3", "t3"),
    ];
    for (from, table) in cases {
        let message = format!("table name \"{table}\" specified more than once");
        refused(&["t1", "t2", "t3"], &[(from, "42712", &message)]);
    }
}

#[test]
fn an_aliased_join_in_a_second_pair_of_parentheses_is_a_syntax_error() {
    let message = "syntax error at or near \")\"";
    refused(
        &["t1", "t2", "t3"],
        &[
            ("((t1 JOIN t2 USING (a)) AS j)", "42601", message),
            ("(((t1 JOIN t2 USING (a)) j))", "42601", message),
            ("(t1 CROSS JOIN ((t2 JOIN t3 USING (a)) AS j))", "42601", message),
        ],
    );
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t1 (a int); CREATE TABLE t2 (a int)");
    execute(&mut s, "SELECT * FROM ((t1 JOIN t2 USING (a)))");
    execute(&mut s, "SELECT * FROM ((t1 JOIN t2 USING (a)) AS j CROSS JOIN t1)");
}
