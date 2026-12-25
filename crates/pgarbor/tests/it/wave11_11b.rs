//! Wave 11 Lane 11B integration tests:
//! - Extended `Parse+Bind+Execute+Sync` single-table PK `UPDATE` fast path (`lock_prepared`,
//!   `start_planned_dml`, `dml_update` trigger/generated-column bypass) across repeated runs,
//!   `RETURNING`, concurrent sessions, and DDL invalidation between `Bind` and `Execute`.
//! - `lock_prepared` parity for multi-table, subquery, view, and `regclass` DML statements.
//! - Bulk `INSERT` wired through `ExecTxn::can_bulk_insert` (including after prior writes in an
//!   implicit batch, duplicate-key fallback with sequences, savepoints/rollback, explicit txns,
//!   `REPEATABLE READ`, and `SERIALIZABLE`).
//! (Pipelined wire-protocol tests live in `pgarbor-wire/src/connection.rs` and `session_loop.rs`.)

use crate::support::{execute, rows, seen, session};
use pgarbor::{Database, OpenOptions, PortalStatus, SessionOptions};
use pgarbor_storage::{MemVfs, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::path::Path;
use std::sync::Arc;

#[test]
fn extended_pk_update_fast_path_and_concurrent_sessions() {
    let db = Database::in_memory().expect("db");
    let mut s1 = session(&db, "main");
    let mut s2 = session(&db, "main");
    execute(&mut s1, "CREATE TABLE b11_acc (id int PRIMARY KEY, b int NOT NULL)");
    execute(&mut s1, "INSERT INTO b11_acc SELECT g, 0 FROM generate_series(1, 200) g");

    let sql = "UPDATE b11_acc SET b = b + 1 WHERE id = $1";
    let (h0, m0) = s1.plan_cache_stats();
    for i in 1..=25 {
        s1.parse("", sql, &[23]).expect("parse s1");
        s1.bind("", "", &[], &[Some(((i % 5) + 1).to_string().into_bytes())], &[])
            .expect("bind s1");
        let out = s1.execute("", 0).expect("exec s1");
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s1.sync().expect("sync s1");

        s2.parse("", sql, &[23]).expect("parse s2");
        s2.bind("", "", &[], &[Some(((i % 5) + 1).to_string().into_bytes())], &[])
            .expect("bind s2");
        let out = s2.execute("", 0).expect("exec s2");
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s2.sync().expect("sync s2");
    }
    let (h1, m1) = s1.plan_cache_stats();
    assert_eq!(m1 - m0, 1);
    assert_eq!(h1 - h0, 24);
    assert_eq!(seen(&mut s1, "SELECT sum(b) FROM b11_acc"), "50");

    // Re-binding a prepared PK UPDATE with RETURNING still returns updated values.
    s1.parse("upd_ret", "UPDATE b11_acc SET b = b + $2 WHERE id = $1 RETURNING id, b", &[23, 23])
        .expect("parse upd_ret");
    s1.bind("", "upd_ret", &[], &[Some(b"1".to_vec()), Some(b"7".to_vec())], &[])
        .expect("bind upd_ret");
    let out = s1.execute("", 0).expect("exec upd_ret");
    assert_eq!(out.rows, vec![vec![Some(b"1".to_vec()), Some(b"17".to_vec())]]);
    s1.sync().expect("sync upd_ret");

    // DDL between Bind and Execute keeps parameters intact across replan/retry.
    s1.parse("upd_ddl", "UPDATE b11_acc SET b = b + $2 WHERE id = $1", &[23, 23])
        .expect("parse upd_ddl");
    // Sync releases Parse's RowExclusive lock so s2's ALTER TABLE runs between Bind and Execute.
    s1.sync().expect("sync parse upd_ddl");
    s1.bind("", "upd_ddl", &[], &[Some(b"2".to_vec()), Some(b"9".to_vec())], &[])
        .expect("bind upd_ddl");
    execute(&mut s2, "ALTER TABLE b11_acc ADD COLUMN tag text DEFAULT 'ok'");
    let out = s1.execute("", 0).expect("exec upd_ddl");
    assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
    s1.sync().expect("sync upd_ddl");
    assert_eq!(seen(&mut s1, "SELECT b FROM b11_acc WHERE id = 2"), "19");
}

#[test]
fn update_trigger_and_generated_column_semantics_preserved() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE b11_gen (id int PRIMARY KEY, a int NOT NULL, d int GENERATED ALWAYS AS (a * 2) STORED);
         INSERT INTO b11_gen (id, a) VALUES (1, 3), (2, 4);
         CREATE TABLE b11_trg (id int PRIMARY KEY, a int NOT NULL);
         INSERT INTO b11_trg VALUES (1, 10);
         CREATE FUNCTION b11_bump() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.a := NEW.a + 100; RETURN NEW; END $$;
         CREATE TRIGGER b11_trg_bu BEFORE UPDATE ON b11_trg FOR EACH ROW EXECUTE FUNCTION b11_bump();",
    );
    execute(&mut s, "UPDATE b11_gen SET a = 11 WHERE id = 1");
    assert_eq!(
        rows(&mut s, "SELECT id, a, d FROM b11_gen ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Int4(11), Datum::Int4(22)],
            vec![Datum::Int4(2), Datum::Int4(4), Datum::Int4(8)],
        ]
    );
    execute(&mut s, "UPDATE b11_trg SET a = 5 WHERE id = 1");
    assert_eq!(seen(&mut s, "SELECT a FROM b11_trg WHERE id = 1"), "105");
}

#[test]
fn lock_prepared_preserves_access_share_locks_for_referenced_objects() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE b11_t1 (id int PRIMARY KEY, v int);
         CREATE TABLE b11_t2 (id int PRIMARY KEY, v int);
         CREATE VIEW b11_v AS SELECT id, v FROM b11_t2;",
    );
    execute(&mut s, "BEGIN");
    s.parse("p_sub", "UPDATE b11_t1 SET v = (SELECT count(*)::int FROM b11_v) WHERE id = $1", &[23])
        .expect("parse p_sub");
    s.bind("", "p_sub", &[], &[Some(b"1".to_vec())], &[]).expect("bind p_sub");
    s.sync().expect("sync p_sub");
    let locks = seen(
        &mut s,
        "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
         WHERE c.relname = 'b11_t2' AND l.mode = 'AccessShareLock'",
    );
    assert_eq!(locks, "1");
    let rx = seen(
        &mut s,
        "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
         WHERE c.relname = 'b11_t1' AND l.mode = 'RowExclusiveLock'",
    );
    assert_eq!(rx, "1");
    execute(&mut s, "ROLLBACK");
}

#[test]
fn bulk_insert_works_with_attempt_logging_and_preserves_rollback_and_mvcc() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let path = Path::new("/wave11_11b_bulk.pga");
    let db = Database::create(
        path,
        &OpenOptions { vfs: Some(Arc::clone(&vfs)), sync: SyncMode::Off, ..Default::default() },
    )
    .expect("create");
    {
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE TABLE b11_bulk (id serial PRIMARY KEY, val int NOT NULL)");
        // Large implicit INSERT using serial batching + sorted bulk run.
        execute(&mut s, "INSERT INTO b11_bulk (val) SELECT g FROM generate_series(1, 500) g");
        assert_eq!(seen(&mut s, "SELECT count(*), min(id), max(id), sum(val) FROM b11_bulk"), "500|1|500|125250");

        // Pipelined implicit batch: first write makes overlay non-empty so mark_attempt enables
        // undo logging; second 300-row INSERT still runs through can_bulk_insert safely.
        s.parse("ins1", "INSERT INTO b11_bulk (id, val) VALUES (501, 501)", &[]).expect("parse ins1");
        s.bind("", "ins1", &[], &[], &[]).expect("bind ins1");
        s.execute("", 0).expect("exec ins1");
        s.parse("ins_many", "INSERT INTO b11_bulk (id, val) SELECT g, g * 2 FROM generate_series(600, 899) g", &[])
            .expect("parse ins_many");
        s.bind("", "ins_many", &[], &[], &[]).expect("bind ins_many");
        let out = s.execute("", 0).expect("exec ins_many");
        assert_eq!(out.status, PortalStatus::Complete { tag: "INSERT 0 300".into() });
        s.sync().expect("sync pipeline");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM b11_bulk"), "801");

        // Duplicate key inside a >128 row batch falls back cleanly with zero partial rows committed.
        let dup = s.simple_query(
            "INSERT INTO b11_bulk (id, val) SELECT CASE WHEN g = 1100 THEN 1 ELSE g END, g FROM generate_series(900, 1150) g",
        );
        assert_eq!(dup.unwrap_err().sqlstate.code(), "23505");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM b11_bulk"), "801");

        // Explicit txn + savepoint rollback keeps exact state and MVCC visibility.
        let mut reader = session(&db, "main");
        execute(&mut reader, "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ");
        assert_eq!(seen(&mut reader, "SELECT count(*) FROM b11_bulk"), "801");

        execute(&mut s, "BEGIN");
        execute(&mut s, "INSERT INTO b11_bulk (id, val) SELECT g, g FROM generate_series(2000, 2299) g");
        execute(&mut s, "SAVEPOINT sp");
        execute(&mut s, "INSERT INTO b11_bulk (id, val) SELECT g, g FROM generate_series(2300, 2599) g");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM b11_bulk"), "1401");
        execute(&mut s, "ROLLBACK TO SAVEPOINT sp");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM b11_bulk"), "1101");
        execute(&mut s, "COMMIT");

        // Reader snapshot remains isolated until its transaction ends.
        assert_eq!(seen(&mut reader, "SELECT count(*) FROM b11_bulk"), "801");
        execute(&mut reader, "COMMIT");
        assert_eq!(seen(&mut reader, "SELECT count(*) FROM b11_bulk"), "1101");

        // SERIALIZABLE implicit bulk insert path stays sound.
        execute(&mut s, "SET default_transaction_isolation = serializable");
        execute(&mut s, "INSERT INTO b11_bulk (id, val) SELECT g, g FROM generate_series(3000, 3199) g");
        execute(&mut s, "RESET default_transaction_isolation");
        assert_eq!(seen(&mut s, "SELECT count(*) FROM b11_bulk"), "1301");
    }
    db.close().expect("close");
    drop(db);

    let reopened = Database::open(
        path,
        &OpenOptions { vfs: Some(vfs), sync: SyncMode::Off, verify: VerifyLevel::Standard, ..Default::default() },
    )
    .expect("reopen");
    let mut s = reopened.session("main", SessionOptions::default()).expect("session");
    assert_eq!(seen(&mut s, "SELECT count(*), max(id) FROM b11_bulk"), "1301|3199");
    reopened.close().expect("close reopened");
    drop(reopened);
}
