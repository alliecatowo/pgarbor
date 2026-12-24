//! `xmin`, `xmax`, `cmin`, `cmax` and `ctid` through SQL. Expected values were taken from PostgreSQL 18.
use crate::support;
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_common::{KvRead, KvWrite, RowHeader};
use pgarbor_core::alloc::row_key;
use pgarbor_core::{SessionRequest, TxnOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The rows of a query over text columns: columns separated by a space, rows by `; `.
fn show(s: &mut Session, sql: &str) -> String {
    let line = |row: Vec<Datum>| {
        let values = row.into_iter().map(|value| match value {
            Datum::Text(t) => t,
            Datum::Null => "-".to_string(),
            other => panic!("expected text from {sql}: {other:?}"),
        });
        values.collect::<Vec<_>>().join(" ")
    };
    rows(s, sql).into_iter().map(line).collect::<Vec<_>>().join("; ")
}

fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (state, message), "{sql}");
}

fn table(s: &mut Session) {
    execute(s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
}

#[test]
fn returning_shows_the_old_and_the_new_version() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    execute(&mut s, "BEGIN");
    for (sql, want) in [
        (
            "UPDATE t SET v = 10 WHERE id = 1 RETURNING old.ctid::text, new.ctid::text, ctid::text, \
             (old.xmin = new.xmin)::text, (old.xmax = new.xmin)::text, new.xmax::text, old.cmin::text, \
             new.cmin::text, (xmin::text = txid_current()::text)::text",
            "(0,1) (0,4) (0,4) false true 0 0 0 true",
        ),
        // The version written and deleted by one transaction has a combo command id, the first one.
        (
            "DELETE FROM t WHERE id = 1 RETURNING ctid::text, (xmax = xmin)::text, cmin::text, cmax::text, new.ctid::text",
            "(0,4) true 0 0 -",
        ),
        ("INSERT INTO t VALUES (4, 4) RETURNING cmin::text, cmax::text, xmax::text, old.xmin::text", "2 2 0 -"),
        // `xmax <> 0` tells an update from an insert.
        (
            "INSERT INTO t VALUES (2, 0) ON CONFLICT (id) DO UPDATE SET v = t.v + 1 RETURNING (xmax <> 0)::text, ctid::text",
            "true (0,6)",
        ),
        (
            "INSERT INTO t VALUES (5, 0) ON CONFLICT (id) DO UPDATE SET v = t.v + 1 RETURNING (xmax <> 0)::text, ctid::text",
            "false (0,7)",
        ),
        ("SELECT id::text, cmin::text, (xmax = 0)::text FROM t ORDER BY id", "2 3 false; 3 0 true; 4 2 true; 5 4 true"),
    ] {
        assert_eq!(show(&mut s, sql), want, "{sql}");
    }
    execute(&mut s, "COMMIT");
    // The existing row's system columns in ON CONFLICT DO UPDATE; the row is locked first.
    let sql = "INSERT INTO t VALUES (3, 0) ON CONFLICT (id) DO UPDATE SET v = t.v + 100 WHERE t.ctid = '(0,3)' \
               RETURNING v::text, old.ctid::text";
    assert_eq!(show(&mut s, sql), "103 (0,3)");
    let sql = "INSERT INTO t VALUES (3, 0) ON CONFLICT (id) DO UPDATE SET v = length(excluded.ctid::text)";
    fails(&mut s, sql, "42703", "column excluded.ctid does not exist");
}

#[test]
fn merge_reads_and_returns_versions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    execute(&mut s, "CREATE TABLE m (id int, v int); INSERT INTO m VALUES (2, 0), (9, 0)");
    let sql = "MERGE INTO t USING m ON t.id = m.id AND t.ctid = '(0,2)' \
               WHEN MATCHED THEN UPDATE SET v = length(m.ctid::text || t.ctid::text) \
               WHEN NOT MATCHED THEN INSERT VALUES (m.id, 1) \
               RETURNING merge_action(), old.ctid::text, new.ctid::text, t.ctid::text, (old.xmax = new.xmin)::text, \
               new.xmax::text, t.cmin::text, t.v::text";
    assert_eq!(show(&mut s, sql), "UPDATE (0,2) (0,4) (0,4) true 0 0 10; INSERT - (0,5) (0,5) - 0 0 1");
    let sql = "MERGE INTO t USING m ON t.id = m.id WHEN MATCHED AND t.ctid IS NOT NULL THEN DELETE";
    fails(&mut s, sql, "42P10", "cannot use system column \"ctid\" in MERGE WHEN condition");
}

#[test]
fn others_see_the_mark_of_a_lock_or_a_delete() {
    let db = Database::in_memory().unwrap();
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    table(&mut a);
    let marks = "SELECT id::text, (xmax <> 0)::text FROM t ORDER BY id";
    assert_eq!(show(&mut b, marks), "1 false; 2 false; 3 false");
    execute(&mut a, "BEGIN; DELETE FROM t WHERE id = 1; SELECT id FROM t WHERE id = 2 FOR UPDATE");
    assert_eq!(show(&mut b, marks), "1 true; 2 true; 3 false");
    assert_eq!(show(&mut a, marks), "2 true; 3 false");
    let own = "SELECT (xmax::text = txid_current()::text)::text FROM t WHERE id = 2";
    assert_eq!(show(&mut a, own), "true");
    execute(&mut a, "ROLLBACK");
    // As in PostgreSQL, the version keeps the id of the transaction that failed to end it.
    assert_eq!(show(&mut b, marks), "1 true; 2 true; 3 false");
    // The next version starts without one.
    execute(&mut b, "UPDATE t SET v = 0 WHERE id = 1");
    assert_eq!(show(&mut b, marks), "1 false; 2 true; 3 false");
}

#[test]
fn new_storage_numbers_rows_in_their_physical_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let at = "SELECT id::text, ctid::text FROM t ORDER BY ctid";
    table(&mut s);
    execute(&mut s, "INSERT INTO t VALUES (4, 4); UPDATE t SET v = 0 WHERE id IN (1, 3)");
    assert_eq!(show(&mut s, at), "2 (0,2); 4 (0,4); 1 (0,5); 3 (0,6)");
    execute(&mut s, "VACUUM FULL t");
    assert_eq!(show(&mut s, at), "2 (0,1); 4 (0,2); 1 (0,3); 3 (0,4)");
    // The indexes still find the rows.
    assert_eq!(show(&mut s, "SELECT ctid::text FROM t WHERE id = 3"), "(0,4)");
    execute(&mut s, "CREATE INDEX down ON t (id DESC)");
    execute(&mut s, "CLUSTER t USING down");
    assert_eq!(show(&mut s, at), "4 (0,1); 3 (0,2); 2 (0,3); 1 (0,4)");
    execute(&mut s, "BEGIN; TRUNCATE t");
    assert_eq!(show(&mut s, "INSERT INTO t VALUES (1, 1) RETURNING ctid::text"), "(0,1)");
    execute(&mut s, "ROLLBACK");
    assert_eq!(show(&mut s, at), "4 (0,1); 3 (0,2); 2 (0,3); 1 (0,4)");
    execute(&mut s, "TRUNCATE t");
    assert_eq!(show(&mut s, "INSERT INTO t VALUES (1, 1) RETURNING ctid::text"), "(0,1)");
}

#[test]
fn partitions_number_their_own_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE q (k int, v int) PARTITION BY LIST (k); CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1); \
         CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2); INSERT INTO q VALUES (1, 1), (2, 2), (1, 3)",
    );
    let sql = "SELECT tableoid::regclass::text, ctid::text FROM q ORDER BY v";
    assert_eq!(show(&mut s, sql), "q1 (0,1); q2 (0,1); q1 (0,2)");
    let sql = "UPDATE q SET k = 2 WHERE v = 3 RETURNING old.tableoid::regclass::text, old.ctid::text, \
               new.tableoid::regclass::text, new.ctid::text";
    assert_eq!(show(&mut s, sql), "q1 (0,2) q2 (0,2)");
}

#[test]
fn foreign_keys_run_commands_of_their_own() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE z (i int); CREATE TABLE a (id int PRIMARY KEY, v int); CREATE TABLE b (p int REFERENCES a); \
         CREATE TABLE c (p int REFERENCES a ON DELETE CASCADE); INSERT INTO a VALUES (1), (2), (3)",
    );
    let next = "INSERT INTO z VALUES (1) RETURNING cmin::text";
    // One for each action, and two for each NO ACTION check: the key, then the rows that refer to it.
    execute(&mut s, "BEGIN; DELETE FROM a WHERE id IN (1, 2)");
    assert_eq!(show(&mut s, next), "7");
    execute(&mut s, "ROLLBACK; BEGIN; UPDATE a SET v = 9 WHERE id = 1");
    assert_eq!(show(&mut s, next), "1");
    execute(&mut s, "ROLLBACK; BEGIN; INSERT INTO c VALUES (1), (2)");
    // The check locks the referenced rows.
    assert_eq!(show(&mut s, "SELECT string_agg((xmax <> 0)::text, ' ' ORDER BY id) FROM a"), "true true false");
    assert_eq!(show(&mut s, next), "3");
    execute(&mut s, "ROLLBACK");
}

/// Rows of files written before version headers: written by a frozen transaction, `ctid` from the row id.
#[test]
fn rows_without_a_header_are_read_and_updated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    let oid: u32 = {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        table(&mut s);
        execute(&mut s, "UPDATE t SET v = v + 10");
        let oid = show(&mut s, "SELECT 't'::regclass::oid::text").parse().unwrap();
        // The file as the version before headers wrote it: the values are the bare tuples.
        let engine = db.engine();
        let raw = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let mut txn = engine.begin(&raw, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        for rowid in 1..=3 {
            let key = row_key(oid, rowid);
            let mut kv = txn.kv("UPDATE");
            let value = kv.get(&key).unwrap().expect("row");
            let tuple = RowHeader::content(&value).unwrap();
            assert_ne!(tuple.len(), value.len(), "new rows have a header");
            kv.put(&key, tuple).unwrap();
        }
        txn.commit().unwrap();
        oid
    };
    assert_ne!(oid, 0);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    let all = "SELECT id::text, v::text, ctid::text, xmin::text, cmin::text, xmax::text FROM t ORDER BY id";
    assert_eq!(show(&mut s, all), "1 11 (0,1) 2 0 0; 2 12 (0,2) 2 0 0; 3 13 (0,3) 2 0 0");
    execute(&mut s, "UPDATE t SET v = 0 WHERE id = 2; DELETE FROM t WHERE id = 3");
    assert_eq!(show(&mut s, "SELECT (xmin::text::int > 2)::text, (ctid > '(0,3)')::text FROM t WHERE id = 2"), "true true");
    assert_eq!(show(&mut s, "SELECT id::text, v::text FROM t ORDER BY id"), "1 11; 2 0");
}

#[test]
fn clauses_without_a_row_version_refuse_system_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    for (sql, state, message) in [
        ("ALTER TABLE t ADD CHECK (cmax IS NULL)", "42P10", "system column \"cmax\" reference in check constraint is invalid"),
        (
            "ALTER TABLE t ADD g text GENERATED ALWAYS AS (cmin::text) STORED",
            "42P10",
            "cannot use system column \"cmin\" in column generation expression",
        ),
        ("CREATE INDEX ON t ((xmin::text))", "0A000", "index creation on system columns is not supported"),
        ("SELECT xmin FROM (SELECT * FROM t) u", "42703", "column \"xmin\" does not exist"),
        ("SELECT id FROM t GROUP BY v HAVING xmin IS NULL", "42803", "column \"t.id\" must appear in the GROUP BY clause or be used in an aggregate function"),
    ] {
        fails(&mut s, sql, state, message);
    }
}

/// The first TRUNCATE after a reopen happens before the table's counters are read from the file. The
/// new rows are still in another storage than the deleted ones, whose cleanup leaves them alone.
#[test]
fn a_truncate_after_reopening_keeps_old_cleanup_off_new_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("marks.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE TABLE t (v int)");
        execute(&mut s, "INSERT INTO t VALUES (1)");
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let (mut old, mut writer, mut locker) = (session(&db, "main"), session(&db, "main"), session(&db, "main"));
    execute(&mut old, "BEGIN");
    execute(&mut old, "SELECT txid_current()");
    execute(&mut writer, "DELETE FROM t");
    execute(&mut writer, "TRUNCATE t");
    execute(&mut writer, "INSERT INTO t VALUES (2)");
    execute(&mut locker, "BEGIN");
    execute(&mut locker, "SELECT v FROM t FOR UPDATE");
    execute(&mut old, "COMMIT");
    assert_eq!(show(&mut writer, "SELECT (xmax <> 0)::text FROM t"), "true");
}

/// Table `h` with two indexes, and rows that heap-only and other updates have moved.
fn updated_rows(s: &mut Session) {
    execute(
        s,
        "CREATE TABLE h (a int PRIMARY KEY, b int, c int); INSERT INTO h SELECT g, g % 2, g FROM generate_series(1, 6) g; \
         CREATE INDEX ON h (b); UPDATE h SET c = 0 WHERE a = 1; UPDATE h SET b = b WHERE a = 3; \
         UPDATE h SET b = 5 WHERE a = 2; UPDATE h SET b = 0 WHERE a = 2",
    );
}

#[test]
fn updated_rows_move_to_the_end() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    updated_rows(s);
    assert_eq!(show(s, "SELECT a::text FROM h"), "4; 5; 6; 1; 3; 2");
    // Index entries point at the first version of a chain of heap-only updates, and a bitmap has their order.
    execute(s, "SET enable_seqscan = off; SET enable_indexscan = off; SET enable_indexonlyscan = off");
    assert_eq!(show(s, "SELECT a::text FROM h WHERE b = 1"), "1; 3; 5");
    assert_eq!(show(s, "SELECT a::text FROM h WHERE b = 0"), "4; 6; 2");
    execute(s, "RESET ALL");
    // The order survives a new storage, and a rewrite by ALTER TABLE.
    execute(s, "VACUUM FULL h");
    assert_eq!(show(s, "SELECT ctid::text, a::text FROM h"), "(0,1) 4; (0,2) 5; (0,3) 6; (0,4) 1; (0,5) 3; (0,6) 2");
    execute(s, "UPDATE h SET c = 1 WHERE a = 5; ALTER TABLE h ALTER c TYPE bigint");
    assert_eq!(show(s, "SELECT ctid::text, a::text FROM h"), "(0,1) 4; (0,2) 6; (0,3) 1; (0,4) 3; (0,5) 2; (0,6) 5");
    // A rolled back update leaves the row where it was.
    execute(s, "BEGIN; UPDATE h SET c = 2 WHERE a = 4");
    assert_eq!(show(s, "SELECT a::text FROM h"), "6; 1; 3; 2; 5; 4");
    execute(s, "ROLLBACK");
    assert_eq!(show(s, "SELECT a::text FROM h"), "4; 6; 1; 3; 2; 5");
}

#[test]
fn vacuumed_space_is_filled_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reuse.pga");
    let at = "SELECT ctid::text, a::text FROM h";
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        let s = &mut s;
        updated_rows(s);
        execute(s, "VACUUM h");
        execute(s, "INSERT INTO h VALUES (7, 1, 7), (8, 1, 8), (9, 0, 9)");
        let want = "(0,2) 7; (0,4) 4; (0,5) 5; (0,6) 6; (0,7) 1; (0,8) 3; (0,9) 8; (0,10) 2; (0,11) 9";
        assert_eq!(show(s, at), want);
        execute(s, "DELETE FROM h WHERE a IN (4, 5)");
        execute(s, "VACUUM h");
        execute(s, "UPDATE h SET c = 9 WHERE a = 6");
    }
    // The file knows which slots are still free.
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "INSERT INTO h VALUES (10, 1, 1), (11, 1, 1)");
    let want = "(0,2) 7; (0,4) 6; (0,5) 10; (0,7) 1; (0,8) 3; (0,9) 8; (0,10) 2; (0,11) 9; (0,12) 11";
    assert_eq!(show(&mut s, at), want);
}

/// The file was written by the build before rows were scanned in the order of their versions: it
/// updated rows (one to a long value), deleted one, and ran VACUUM FULL on `u`.
#[test]
fn file_written_before_row_placement_returns_the_same_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/row-placement-v1.pga"), &path).unwrap();
    let t = "SELECT ctid::text, id::text, left(v, 3) FROM t";
    let u = "SELECT ctid::text, id::text, v::text FROM u";
    // What that build returned.
    let old_t = "(0,9) 1 one; (0,7) 2 two; (0,3) 3 v3; (0,8) 4 xxx; (0,6) 6 v6";
    let old_u = "(0,3) 1 10; (0,1) 2 2; (0,2) 3 3";
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    assert_eq!(show(&mut s, t), old_t);
    assert_eq!(show(&mut s, u), old_u);
    assert_eq!(show(&mut s, "SELECT length(v)::text FROM t WHERE id = 4"), "9000");
    execute(&mut s, "UPDATE t SET v = 'new' WHERE id = 3");
    execute(&mut s, "INSERT INTO t VALUES (7, 'v7')");
    execute(&mut s, "VACUUM t");
    execute(&mut s, "INSERT INTO t VALUES (8, 'v8')");
    let ids = "SELECT string_agg(id::text, ',' ORDER BY id) FROM t";
    assert_eq!(show(&mut s, ids), "1,2,3,4,6,7,8");
    assert_eq!(show(&mut s, "SELECT count(*)::text || ' ' || count(DISTINCT ctid)::text FROM t"), "7 7");
    assert_eq!(show(&mut s, "SELECT v FROM t WHERE id = 3"), "new");
    let written = show(&mut s, t);
    drop(s);
    db.close().unwrap();
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(show(&mut session(&db, "main"), t), written);
}
