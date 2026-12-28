//! Wave 6A tests: O(log N) bulk `DELETE` via `RangeDelete`, fast `ADD PRIMARY KEY` / `CREATE INDEX`,
//! and bulk `serial` `INSERT` with strict MVCC snapshot isolation, duplicate-key error ordering,
//! and lock-aware fallbacks.

use crate::support::{self, execute, rows, seen, session, while_waiting};
use pgarbor::{Database, Datum, SessionOptions, StatementResult};

fn scalar(s: &mut pgarbor::Session, sql: &str) -> String {
    seen(s, sql)
}

fn tag(s: &mut pgarbor::Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap();
    match out.into_iter().next().unwrap().result {
        StatementResult::Command { tag } | StatementResult::Rows { tag, .. } => tag,
        other => panic!("expected command tag for `{sql}`, got {other:?}"),
    }
}

fn err_code(s: &mut pgarbor::Session, sql: &str) -> (String, String, Option<String>) {
    let e = s.simple_query(sql).unwrap_err();
    (e.sqlstate.code().to_string(), e.message.clone(), e.detail.clone())
}

#[test]
fn bulk_delete_correctness_mvcc_isolation_and_monotonic_rowid() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");

    execute(&mut a, "CREATE TABLE bd (id int primary key, v text)");
    execute(&mut a, "CREATE INDEX bd_v_idx ON bd (v)");
    execute(&mut a, "INSERT INTO bd SELECT g, 'val-' || g FROM generate_series(1, 5000) g");

    // Pin a REPEATABLE READ snapshot in session B before bulk DELETE.
    execute(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(scalar(&mut b, "SELECT count(*) FROM bd"), "5000");
    assert_eq!(scalar(&mut b, "SELECT v FROM bd WHERE id = 2500"), "val-2500");

    // Table-wide DELETE in session A hits the O(log N) RangeDelete path.
    assert_eq!(tag(&mut a, "DELETE FROM bd"), "DELETE 5000");
    assert_eq!(scalar(&mut a, "SELECT count(*) FROM bd"), "0");
    assert_eq!(rows(&mut a, "SELECT id FROM bd WHERE id = 2500").len(), 0);
    assert_eq!(rows(&mut a, "SELECT id FROM bd WHERE v = 'val-2500'").len(), 0);

    // Session B's open REPEATABLE READ snapshot still sees every pre-delete row.
    assert_eq!(scalar(&mut b, "SELECT count(*) FROM bd"), "5000");
    assert_eq!(scalar(&mut b, "SELECT v FROM bd WHERE id = 1"), "val-1");
    assert_eq!(scalar(&mut b, "SELECT v FROM bd WHERE id = 5000"), "val-5000");
    execute(&mut b, "COMMIT");
    assert_eq!(scalar(&mut b, "SELECT count(*) FROM bd"), "0");

    // Rowid stays monotonic after RangeDelete (new row gets rowid > 5000).
    execute(&mut a, "INSERT INTO bd VALUES (1, 'reborn')");
    assert_eq!(scalar(&mut a, "SELECT count(*) FROM bd"), "1");
    assert_eq!(scalar(&mut a, "SELECT v FROM bd WHERE id = 1"), "reborn");
    assert_eq!(scalar(&mut a, "SELECT (ctid::text <> '(0,1)')::text FROM bd WHERE id = 1"), "true");
    // Deleting an already-empty table returns DELETE 0 cleanly.
    execute(&mut a, "DELETE FROM bd");
    assert_eq!(tag(&mut a, "DELETE FROM bd"), "DELETE 0");
}

#[test]
fn bulk_delete_txn_rollback_reinsert_and_fallback_paths() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t1 (id int primary key, v text)");
    execute(&mut s, "INSERT INTO t1 SELECT g, 'r' || g FROM generate_series(1, 200) g");

    // DELETE then ROLLBACK keeps every row.
    execute(&mut s, "BEGIN");
    assert_eq!(tag(&mut s, "DELETE FROM t1"), "DELETE 200");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "0");
    execute(&mut s, "ROLLBACK");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "200");

    // DELETE then INSERT overlapping PK inside same txn -> sees new row only.
    execute(&mut s, "BEGIN");
    assert_eq!(tag(&mut s, "DELETE FROM t1"), "DELETE 200");
    execute(&mut s, "INSERT INTO t1 VALUES (1, 'after-delete')");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "1");
    assert_eq!(scalar(&mut s, "SELECT v FROM t1 WHERE id = 1"), "after-delete");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "1");
    assert_eq!(scalar(&mut s, "SELECT v FROM t1 WHERE id = 1"), "after-delete");

    // INSERT then DELETE inside same txn.
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO t1 SELECT g, 'x' FROM generate_series(2, 50) g");
    assert_eq!(tag(&mut s, "DELETE FROM t1"), "DELETE 50");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "0");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "0");

    // Savepoint rollback restores rows (falls back from RangeDelete when logging).
    execute(&mut s, "INSERT INTO t1 SELECT g, 's' || g FROM generate_series(1, 20) g");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SAVEPOINT sp1");
    assert_eq!(tag(&mut s, "DELETE FROM t1"), "DELETE 20");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "0");
    execute(&mut s, "ROLLBACK TO SAVEPOINT sp1");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "20");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t1"), "20");

    // RETURNING falls back cleanly.
    assert_eq!(rows(&mut s, "DELETE FROM t1 RETURNING id").len(), 20);

    // Referencing FK falls back cleanly.
    execute(&mut s, "CREATE TABLE parent (id int primary key)");
    execute(&mut s, "CREATE TABLE child (id int references parent(id))");
    execute(&mut s, "INSERT INTO parent VALUES (1), (2)");
    execute(&mut s, "INSERT INTO child VALUES (1)");
    let (code, _, _) = err_code(&mut s, "DELETE FROM parent");
    assert_eq!(code, "23503");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM parent"), "2");

    // BEFORE DELETE row trigger falls back cleanly.
    execute(&mut s, "CREATE TABLE trig_t (id int primary key)");
    execute(&mut s, "INSERT INTO trig_t VALUES (1), (2), (3)");
    execute(
        &mut s,
        "CREATE FUNCTION skip_two() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.id = 2 THEN RETURN NULL; END IF; RETURN OLD; END; $$",
    );
    execute(&mut s, "CREATE TRIGGER tr_skip BEFORE DELETE ON trig_t FOR EACH ROW EXECUTE FUNCTION skip_two()");
    assert_eq!(tag(&mut s, "DELETE FROM trig_t"), "DELETE 2");
    assert_eq!(scalar(&mut s, "SELECT id FROM trig_t"), "2");
}

#[test]
fn bulk_delete_falls_back_when_other_session_holds_row_lock() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE lk (id int primary key, v text)");
    execute(&mut s, "INSERT INTO lk SELECT g, 'v' || g FROM generate_series(1, 50) g");

    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "SELECT id FROM lk WHERE id = 25 FOR UPDATE");

    // DELETE FROM lk must see holder's key lock, fall back to row-by-row locking, and wait.
    let _ = while_waiting(&db, &["DELETE FROM lk"], || {
        execute(&mut holder, "UPDATE lk SET v = 'updated' WHERE id = 25");
        execute(&mut holder, "COMMIT");
    });
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM lk"), "0");
}

#[test]
fn add_primary_key_and_indexes_int4_int8_duplicates_and_mask() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");

    // Int4 PK on shuffled data with unindexed text column.
    execute(&mut s, "CREATE TABLE pk4 (id int, pad text)");
    execute(&mut s, "INSERT INTO pk4 SELECT ((g * 7919) % 5000), repeat('x', 40) FROM generate_series(0, 4999) g");
    execute(&mut s, "ALTER TABLE pk4 ADD PRIMARY KEY (id)");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM pk4"), "5000");
    assert_eq!(scalar(&mut s, "SELECT id FROM pk4 ORDER BY id DESC LIMIT 1"), "4999");
    assert_eq!(scalar(&mut s, "SELECT id FROM pk4 WHERE id = 1234"), "1234");

    // Int8 PK with negative, zero, and positive values.
    execute(&mut s, "CREATE TABLE pk8 (id bigint, pad text)");
    execute(&mut s, "INSERT INTO pk8 VALUES (100000000000, 'a'), (-50000000000, 'b'), (0, 'c'), (42, 'd')");
    execute(&mut s, "ALTER TABLE pk8 ADD PRIMARY KEY (id)");
    assert_eq!(scalar(&mut s, "SELECT id FROM pk8 ORDER BY id ASC LIMIT 1"), "-50000000000");
    assert_eq!(scalar(&mut s, "SELECT id FROM pk8 ORDER BY id DESC LIMIT 1"), "100000000000");

    // Duplicate error ordering: earliest second physical rowid wins.
    execute(&mut s, "CREATE TABLE dup4 (id int, pad text)");
    execute(&mut s, "INSERT INTO dup4 VALUES (20, 'a'), (10, 'b'), (10, 'c'), (20, 'd')");
    let (code, msg, detail) = err_code(&mut s, "ALTER TABLE dup4 ADD PRIMARY KEY (id)");
    assert_eq!(code, "23505");
    assert!(msg.contains("could not create unique index"), "got: {msg}");
    assert_eq!(detail.as_deref(), Some("Key (id)=(10) is duplicated."));

    execute(&mut s, "CREATE TABLE dup8 (id bigint, pad text)");
    execute(&mut s, "INSERT INTO dup8 VALUES (2, 'a'), (1, 'b'), (1, 'c'), (2, 'd')");
    let (code, _, detail) = err_code(&mut s, "ALTER TABLE dup8 ADD PRIMARY KEY (id)");
    assert_eq!(code, "23505");
    assert_eq!(detail.as_deref(), Some("Key (id)=(1) is duplicated."));

    // Non-unique DESC NULLS FIRST index on Int4 with NULLs and duplicates.
    execute(&mut s, "CREATE TABLE nu4 (id int, pad text)");
    execute(&mut s, "INSERT INTO nu4 VALUES (1, 'a'), (NULL, 'b'), (3, 'c'), (1, 'd'), (NULL, 'e')");
    execute(&mut s, "CREATE INDEX nu4_desc_idx ON nu4 (id DESC NULLS FIRST)");
    let got = rows(&mut s, "SELECT id FROM nu4 ORDER BY id DESC NULLS FIRST");
    assert_eq!(
        got,
        vec![
            vec![Datum::Null],
            vec![Datum::Null],
            vec![Datum::Int4(3)],
            vec![Datum::Int4(1)],
            vec![Datum::Int4(1)],
        ]
    );

    // Shuffled Int4 DESC index exercising radix_sort_u32_pairs with flipped order keys.
    execute(&mut s, "CREATE TABLE shuf_desc (id int, pad text)");
    execute(&mut s, "INSERT INTO shuf_desc SELECT ((g * 7919) % 1000) - 500, 'p' FROM generate_series(0, 999) g");
    execute(&mut s, "CREATE INDEX shuf_desc_idx ON shuf_desc (id DESC)");
    assert_eq!(scalar(&mut s, "SELECT id FROM shuf_desc ORDER BY id DESC LIMIT 1"), "499");
    assert_eq!(scalar(&mut s, "SELECT id FROM shuf_desc ORDER BY id ASC LIMIT 1"), "-500");

    // Same-transaction CREATE TABLE + bulk INSERT + ADD PRIMARY KEY (overlay overlaps table range).
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TABLE same_txn_pk (id int, pad text)");
    execute(&mut s, "INSERT INTO same_txn_pk SELECT ((g * 7919) % 500), 'x' FROM generate_series(0, 499) g");
    execute(&mut s, "ALTER TABLE same_txn_pk ADD PRIMARY KEY (id)");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM same_txn_pk"), "500");
    assert_eq!(scalar(&mut s, "SELECT id FROM same_txn_pk ORDER BY id DESC LIMIT 1"), "499");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT id FROM same_txn_pk WHERE id = 250"), "250");

    // General path with needed-column mask: expression + partial + INCLUDE.
    execute(&mut s, "CREATE TABLE gen_idx (a int, b text, c text)");
    execute(&mut s, "INSERT INTO gen_idx VALUES (1, 'Alpha', 'skip1'), (2, 'beta', 'skip2'), (3, 'Gamma', 'skip3')");
    execute(&mut s, "CREATE UNIQUE INDEX gen_idx_expr ON gen_idx (lower(b)) INCLUDE (a) WHERE a >= 2");
    assert_eq!(scalar(&mut s, "SELECT a FROM gen_idx WHERE lower(b) = 'gamma'"), "3");

    // NULLs NOT DISTINCT duplicate detection.
    execute(&mut s, "CREATE TABLE nnd (id int)");
    execute(&mut s, "INSERT INTO nnd VALUES (1), (NULL), (NULL)");
    let (code, _, detail) = err_code(&mut s, "CREATE UNIQUE INDEX nnd_idx ON nnd (id) NULLS NOT DISTINCT");
    assert_eq!(code, "23505");
    assert_eq!(detail.as_deref(), Some("Key (id)=(null) is duplicated."));
}

#[test]
fn bulk_serial_inserts_and_fallbacks() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");

    // Bulk serial INSERT inside 1 txn.
    execute(&mut s, "CREATE TABLE ser (id serial primary key, payload text)");
    execute(&mut s, "BEGIN");
    assert_eq!(
        tag(&mut s, "INSERT INTO ser (payload) SELECT 'row-' || g FROM generate_series(1, 5000) g"),
        "INSERT 0 5000"
    );
    assert_eq!(scalar(&mut s, "SELECT currval('ser_id_seq')"), "5000");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM ser"), "5000");
    assert_eq!(scalar(&mut s, "SELECT min(id) FROM ser"), "1");
    assert_eq!(scalar(&mut s, "SELECT max(id) FROM ser"), "5000");
    assert_eq!(scalar(&mut s, "SELECT payload FROM ser WHERE id = 2500"), "row-2500");

    // Next single-row insert continues seamlessly at 5001.
    execute(&mut s, "INSERT INTO ser (payload) VALUES ('tail')");
    assert_eq!(scalar(&mut s, "SELECT max(id) FROM ser"), "5001");

    // Duplicate key fallback after setval collision reports 23505 without corrupting existing rows.
    execute(&mut s, "SELECT setval('ser_id_seq', 4998)");
    let (code, _, detail) = err_code(
        &mut s,
        "INSERT INTO ser (payload) SELECT 'dup-' || g FROM generate_series(1, 5) g",
    );
    assert_eq!(code, "23505");
    assert_eq!(detail.as_deref(), Some("Key (id)=(4999) already exists."));
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM ser"), "5001");

    // Delete max key and bulk insert overlapping range in same txn (tombstone safety).
    execute(&mut s, "BEGIN");
    execute(&mut s, "DELETE FROM ser WHERE id = 5001");
    execute(&mut s, "INSERT INTO ser (id, payload) SELECT g, 'new-' || g FROM generate_series(5001, 5020) g");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM ser"), "5020");
    assert_eq!(scalar(&mut s, "SELECT payload FROM ser WHERE id = 5001"), "new-5001");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT payload FROM ser WHERE id = 5001"), "new-5001");

    // Descending key batch falls back cleanly.
    execute(&mut s, "CREATE TABLE desc_ins (id int primary key, v text)");
    assert_eq!(
        tag(&mut s, "INSERT INTO desc_ins SELECT 500 - g, 'd' FROM generate_series(1, 500) g"),
        "INSERT 0 500"
    );
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM desc_ins"), "500");
    assert_eq!(scalar(&mut s, "SELECT min(id) FROM desc_ins"), "0");
    assert_eq!(scalar(&mut s, "SELECT max(id) FROM desc_ins"), "499");

    // ON CONFLICT, NOT NULL, CHECK, and trigger fallbacks.
    execute(&mut s, "INSERT INTO desc_ins VALUES (0, 'x') ON CONFLICT (id) DO NOTHING");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM desc_ins"), "500");

    execute(&mut s, "CREATE TABLE nn_ins (id int primary key, v text not null)");
    let (code, _, _) = err_code(&mut s, "INSERT INTO nn_ins VALUES (1, 'ok'), (2, NULL)");
    assert_eq!(code, "23502");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM nn_ins"), "0");

    execute(&mut s, "CREATE TABLE chk_ins (id int primary key, v int check (v > 0))");
    let (code, _, _) = err_code(&mut s, "INSERT INTO chk_ins VALUES (1, 10), (2, -5)");
    assert_eq!(code, "23514");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM chk_ins"), "0");

    // Same-transaction CREATE TABLE + bulk serial INSERT (sequence lives in overlay).
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TABLE same_txn_ser (id serial primary key, v text)");
    assert_eq!(
        tag(&mut s, "INSERT INTO same_txn_ser (v) SELECT 's-' || g FROM generate_series(1, 200) g"),
        "INSERT 0 200"
    );
    assert_eq!(scalar(&mut s, "SELECT currval('same_txn_ser_id_seq')"), "200");
    execute(&mut s, "COMMIT");
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM same_txn_ser"), "200");
}

#[test]
fn bulk_delete_and_insert_concurrent_session_sanity() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    execute(&mut s, "CREATE TABLE conc (id int primary key, v int)");
    execute(&mut s, "INSERT INTO conc SELECT g, g FROM generate_series(1, 100) g");

    let mut locker = session(&db, "main");
    execute(&mut locker, "BEGIN");
    execute(&mut locker, "INSERT INTO conc VALUES (101, 101)");

    // Session s inserts 101..=105 while locker holds key lock on 101; waits cleanly
    // until locker rolls back, then inserts all 5 rows.
    let _ = support::while_waiting(&db, &["INSERT INTO conc SELECT g, g FROM generate_series(101, 105) g"], || {
        execute(&mut locker, "ROLLBACK");
    });
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM conc"), "105");

    // Reverse direction: a bulk insert (>= 128 rows) in an open txn acquires Exclusive lock
    // so a concurrent overlapping single-row insert waits and reports 23505 after commit,
    // while a concurrent SELECT (AccessShare) continues unimpeded.
    let mut bulk = session(&db, "main");
    let mut reader = session(&db, "main");
    execute(&mut bulk, "BEGIN");
    execute(&mut bulk, "INSERT INTO conc SELECT g, g FROM generate_series(201, 400) g");
    assert_eq!(scalar(&mut reader, "SELECT count(*) FROM conc"), "105");
    let out = support::while_waiting(&db, &["INSERT INTO conc VALUES (250, 250)"], || {
        execute(&mut bulk, "COMMIT");
    });
    assert!(out[0].starts_with("23505 "), "expected 23505 duplicate key, got {:?}", out);
    assert_eq!(scalar(&mut reader, "SELECT count(*) FROM conc"), "305");
}
