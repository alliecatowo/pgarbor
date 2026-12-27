//! Backward index scans (`ORDER BY ... DESC LIMIT 1`, `max(id)`, cursors, and posting lists).
use crate::support::{execute, rows, seen, session};
use pgarbor::Database;

#[test]
fn order_by_desc_limit_and_max_across_mutations() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "NULL");
    assert!(rows(&mut s, "SELECT id FROM t ORDER BY id DESC LIMIT 1").is_empty());

    execute(&mut s, "INSERT INTO t VALUES (10, 'a')");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "10");
    assert_eq!(seen(&mut s, "SELECT id FROM t ORDER BY id DESC LIMIT 1"), "10");

    execute(&mut s, "INSERT INTO t SELECT g, 'x' || g FROM generate_series(1, 500) g WHERE g <> 10");
    execute(&mut s, "DELETE FROM t WHERE id >= 498");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "497");
    assert_eq!(seen(&mut s, "SELECT id FROM t ORDER BY id DESC LIMIT 1"), "497");
    assert_eq!(
        seen(&mut s, "SELECT string_agg(id::text, ',' ORDER BY id DESC) FROM (SELECT id FROM t ORDER BY id DESC LIMIT 3) q"),
        "497,496,495"
    );

    // Uncommitted overlay writes, deletes, and savepoint rollbacks.
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO t VALUES (900, 'new'), (901, 'top')");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "901");
    assert_eq!(seen(&mut s, "SELECT id FROM t ORDER BY id DESC LIMIT 1"), "901");
    execute(&mut s, "SAVEPOINT sp");
    execute(&mut s, "DELETE FROM t WHERE id = 901");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "900");
    assert_eq!(seen(&mut s, "SELECT id FROM t ORDER BY id DESC LIMIT 1"), "900");
    execute(&mut s, "ROLLBACK TO SAVEPOINT sp");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "901");
    execute(&mut s, "DELETE FROM t WHERE id >= 495");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "494");
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM t"), "494");
}

#[test]
fn backward_scan_nulls_desc_index_and_posting_lists() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (k int, seq int)");
    // More than SCAN_BATCH (256) rows sharing one key so the built posting list spans a batch.
    execute(&mut s, "INSERT INTO p SELECT 7, g FROM generate_series(1, 320) g");
    execute(&mut s, "INSERT INTO p VALUES (1, 1), (9, 1), (NULL, 1), (NULL, 2)");
    execute(&mut s, "CREATE INDEX p_k_idx ON p (k)");
    execute(&mut s, "CREATE INDEX p_k_desc_idx ON p (k DESC NULLS LAST)");
    // Insert extra rows after index build (unmarked entries alongside built posting list).
    execute(&mut s, "INSERT INTO p VALUES (7, 321), (7, 322)");

    assert_eq!(
        seen(&mut s, "SELECT k FROM p ORDER BY k DESC NULLS FIRST LIMIT 1"),
        "NULL"
    );
    assert_eq!(
        seen(&mut s, "SELECT k FROM p ORDER BY k DESC NULLS LAST LIMIT 1"),
        "9"
    );
    assert_eq!(seen(&mut s, "SELECT max(k) FROM p"), "9");

    // Verify all 322 duplicate rows for k = 7 are yielded without dropping or duplicating entries.
    assert_eq!(
        seen(&mut s, "SELECT count(*) FROM (SELECT k FROM p WHERE k = 7 ORDER BY k DESC) q"),
        "322"
    );
    // Range query crossing into and out of the posting list.
    execute(&mut s, "SET enable_seqscan = off");
    assert_eq!(
        seen(&mut s, "SELECT count(*) FROM (SELECT k FROM p WHERE k >= 7 AND k <= 9 ORDER BY k DESC) q"),
        "323"
    );
    assert_eq!(
        seen(&mut s, "SELECT k FROM p WHERE k IS NOT NULL ORDER BY k DESC LIMIT 1"),
        "9"
    );
}

#[test]
fn backward_scan_with_cursors() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c (id int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO c SELECT g FROM generate_series(1, 300) g");
    execute(&mut s, "SET enable_seqscan = off");

    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE rev_cur NO SCROLL CURSOR FOR SELECT id FROM c ORDER BY id DESC");
    assert_eq!(seen(&mut s, "FETCH 1 FROM rev_cur"), "300");
    assert_eq!(seen(&mut s, "FETCH 1 FROM rev_cur"), "299");
    execute(&mut s, "CLOSE rev_cur");

    execute(&mut s, "DECLARE scr SCROLL CURSOR FOR SELECT id FROM c ORDER BY id");
    assert_eq!(seen(&mut s, "FETCH LAST FROM scr"), "300");
    assert_eq!(seen(&mut s, "FETCH PRIOR FROM scr"), "299");
    assert_eq!(seen(&mut s, "FETCH PRIOR FROM scr"), "298");
    execute(&mut s, "CLOSE scr");
    execute(&mut s, "COMMIT");
}

#[test]
fn backward_scan_50k_rows_correctness() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int PRIMARY KEY, payload int)");
    execute(&mut s, "INSERT INTO big SELECT g, g * 2 FROM generate_series(1, 50000) g");
    execute(&mut s, "SET enable_seqscan = off");

    assert_eq!(seen(&mut s, "SELECT id FROM big ORDER BY id DESC LIMIT 1"), "50000");
    assert_eq!(seen(&mut s, "SELECT max(id) FROM big"), "50000");
    assert_eq!(
        seen(&mut s, "SELECT string_agg(id::text, ',' ORDER BY id DESC) FROM (SELECT id FROM big ORDER BY id DESC LIMIT 5) q"),
        "50000,49999,49998,49997,49996"
    );
    assert_eq!(
        seen(&mut s, "SELECT id FROM big WHERE id < 25000 ORDER BY id DESC LIMIT 1"),
        "24999"
    );
}
