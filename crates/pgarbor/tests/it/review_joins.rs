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
