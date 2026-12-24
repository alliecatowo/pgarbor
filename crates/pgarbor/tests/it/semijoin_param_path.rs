//! A table is not looked up by a column of a semijoin's right side once the semijoin is done: no row has it any
//! more. PostgreSQL 18.6 returns the rows below.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn exists_on_a_from_item_beside_a_join_to_the_target() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int PRIMARY KEY, d text)");
    execute(&mut s, "INSERT INTO b VALUES (1, 'a'), (2, 'b')");
    let exists = "EXISTS (SELECT 1 FROM b t WHERE t.id = v.id) AND b.id = v.id";
    let select = format!("SELECT b.d FROM (SELECT 2 AS id OFFSET 0) v, b WHERE {exists}");
    assert_eq!(rows(&mut s, &select).len(), 1);
    execute(&mut s, &format!("UPDATE b SET d = 'c' FROM (SELECT 2 AS id) v WHERE {exists}"));
    assert_eq!(rows(&mut s, "SELECT 1 FROM b WHERE d = 'c'").len(), 1);
    execute(&mut s, &format!("DELETE FROM b USING (SELECT 2 AS id) v WHERE {exists}"));
    assert_eq!(rows(&mut s, "SELECT * FROM b").len(), 1);
}

/// Rows made unique by a key that is an expression or renames a column's type, then an index looked up by them.
#[test]
fn an_index_is_looked_up_by_the_key_that_rows_were_made_unique_by() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u (x int)");
    execute(&mut s, "INSERT INTO u VALUES (1), (1), (2), (NULL)");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO t SELECT i FROM generate_series(1, 20000) i");
    execute(&mut s, "ANALYZE");
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");
    let found = rows(&mut s, "SELECT id FROM t WHERE id IN (SELECT x + 1 FROM u) ORDER BY 1");
    assert_eq!(found, support::expected_ids(&[2, 3]));
    execute(&mut s, "RESET enable_hashjoin");
    execute(&mut s, "RESET enable_mergejoin");

    execute(&mut s, "CREATE TABLE p (id int8 PRIMARY KEY, ref int8 REFERENCES p) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    let keys = "SELECT cr.relname, co.conname, p.conname FROM pg_constraint co JOIN pg_class cr ON cr.oid = co.conrelid \
        LEFT JOIN pg_class cf ON cf.oid = co.confrelid LEFT JOIN pg_constraint p ON p.oid = co.conparentid \
        WHERE co.contype = 'f' AND cr.oid IN (SELECT relid FROM pg_partition_tree('p')) ORDER BY 1, 2, 3";
    assert_eq!(rows(&mut s, keys).len(), 3);
}
