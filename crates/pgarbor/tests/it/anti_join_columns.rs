//! An antijoin made of a left join (`LEFT JOIN ... WHERE y.b IS NULL`) gives NULL for the columns of the side that has no
//! partner, and every form that reads those columns works. Each answer is what PostgreSQL 18.7 gives for the same statements.
use crate::support;
use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn fixture(s: &mut Session) {
    execute(s, "CREATE TABLE x (id int PRIMARY KEY, a int); CREATE TABLE y (id int PRIMARY KEY, b int, c text)");
    execute(s, "INSERT INTO x VALUES (1,1),(2,2),(3,NULL); INSERT INTO y VALUES (1,2,'two'),(2,NULL,'null')");
    execute(s, "CREATE TABLE o (id int PRIMARY KEY, x_id int REFERENCES x, note text); INSERT INTO o VALUES (1,1,'a')");
}

#[test]
fn a_left_join_antijoin_reads_the_columns_of_the_missing_side() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    fixture(s);
    let from = "FROM x LEFT JOIN y ON x.a = y.b WHERE y.b IS NULL";
    assert_eq!(seen(s, &format!("SELECT x.id, y.id {from} ORDER BY 1")), "1|NULL; 3|NULL");
    assert_eq!(seen(s, &format!("SELECT * {from} ORDER BY 1")), "1|1|NULL|NULL|NULL; 3|NULL|NULL|NULL|NULL");
    assert_eq!(seen(s, &format!("SELECT x.* {from} ORDER BY 1")), "1|1; 3|NULL");
    assert_eq!(seen(s, &format!("SELECT x.id, y.c {from} ORDER BY 1")), "1|NULL; 3|NULL");
    assert_eq!(seen(s, &format!("SELECT x.id, y {from} ORDER BY 1")), "1|NULL; 3|NULL");
    assert_eq!(seen(s, &format!("SELECT x.id, y.c IS NULL {from} ORDER BY 1")), "1|t; 3|t");
    assert_eq!(seen(s, &format!("SELECT coalesce(y.c, 'none'), count(*) {from} GROUP BY 1 ORDER BY 1")), "none|2");
    assert_eq!(seen(s, &format!("SELECT count(y.b), count(*) {from}")), "0|2");
    assert_eq!(seen(s, "SELECT * FROM x LEFT JOIN y ON x.id = y.id WHERE y.id IS NULL ORDER BY 1"), "3|NULL|NULL|NULL|NULL");
    assert_eq!(seen(s, "SELECT x.id, y.c FROM x LEFT JOIN y ON y.b = x.a WHERE y.b IS NULL ORDER BY 1"), "1|NULL; 3|NULL");
}

#[test]
fn a_right_join_written_the_other_way_round_reads_the_columns_of_the_missing_side() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    fixture(s);
    let got = seen(s, "SELECT y.id, x.id FROM y RIGHT JOIN x ON x.a = y.b WHERE y.b IS NULL ORDER BY 2");
    assert_eq!(got, "NULL|1; NULL|3");
    let got = seen(s, "SELECT y.c, x.id FROM y RIGHT JOIN x ON x.a = y.b WHERE y.b IS NULL ORDER BY 2");
    assert_eq!(got, "NULL|1; NULL|3");
}

#[test]
fn an_antijoin_on_a_foreign_key_child_reads_the_columns_of_the_child() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    fixture(s);
    let from = "FROM x LEFT JOIN o ON o.x_id = x.id WHERE o.x_id IS NULL";
    assert_eq!(seen(s, &format!("SELECT x.id, o.* {from} ORDER BY 1")), "2|NULL|NULL|NULL; 3|NULL|NULL|NULL");
    assert_eq!(seen(s, &format!("SELECT x.id, o.note {from} ORDER BY 1")), "2|NULL; 3|NULL");
    let from = "FROM x LEFT JOIN o ON o.x_id = x.id WHERE o.id IS NULL";
    assert_eq!(seen(s, &format!("SELECT x.id, o.* {from} ORDER BY 1")), "2|NULL|NULL|NULL; 3|NULL|NULL|NULL");
}

#[test]
fn an_antijoin_in_a_sub_select_of_delete_using_reads_the_columns_of_the_missing_side() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    fixture(s);
    let sql = "WITH d AS (DELETE FROM x USING (SELECT x.id, o.note FROM x LEFT JOIN o ON o.x_id = x.id WHERE o.x_id IS NULL) d \
               WHERE d.id = x.id AND d.note IS NULL RETURNING x.id) SELECT count(*) FROM d";
    assert_eq!(seen(s, sql), "2");
    assert_eq!(seen(s, "SELECT id FROM x ORDER BY id"), "1");
}

#[test]
fn a_condition_of_an_outer_join_rejects_the_rows_a_join_inside_its_matched_side_fills_with_nulls() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    // `t2.y > 1` is never true of a filled row, so the join of t0 and t2 is an inner one, and `t2.y IS NULL` above asks
    // for the rows of t1 without a partner.
    execute(s, "CREATE TABLE t0 (id int PRIMARY KEY, x int, y int NOT NULL); CREATE TABLE t1 (LIKE t0); CREATE TABLE t2 (LIKE t0 INCLUDING ALL)");
    execute(s, "INSERT INTO t1 VALUES (2,3,1); ANALYZE t1");
    let inner = "t0 LEFT JOIN t2 ON t0.x = t2.x AND t2.y > 1";
    let on = "t0.y = t1.x AND t2.y > 1";
    for from in [format!("({inner}) RIGHT JOIN t1 ON {on}"), format!("t1 LEFT JOIN ({inner}) ON {on}")] {
        assert_eq!(seen(s, &format!("SELECT t0.y, t2.id, t1.id FROM {from} WHERE t2.y IS NULL")), "NULL|NULL|2");
    }
}
