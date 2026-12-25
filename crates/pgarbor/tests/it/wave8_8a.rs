//! Wave 8 Lane 8A integration tests: cached GUC derivation parity, extended `open_portal` fast
//! path and DDL invalidation, fresh-session `pg_proc LIMIT 1` & login triggers, explicit-txn
//! bulk inserts with savepoints/MVCC, single-row PK `UPDATE` hot paths, and sequence durability.

use crate::support::{execute, rows, seen, session, while_waiting};
use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_storage::{MemVfs, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::path::Path;
use std::sync::Arc;

#[test]
fn cached_guc_derivation_follows_set_local_reset_and_rollback() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE guc_t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO guc_t VALUES (1, 10)");

    // default_transaction_read_only cached in ensure_txn_with.
    execute(&mut s, "SET default_transaction_read_only = on");
    let err = s.simple_query("INSERT INTO guc_t VALUES (2, 20)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "25006");
    execute(&mut s, "SET default_transaction_read_only = off");
    execute(&mut s, "INSERT INTO guc_t VALUES (2, 20)");

    // default_transaction_isolation cached in ensure_txn_with.
    execute(&mut s, "SET default_transaction_isolation = 'repeatable read'");
    assert_eq!(seen(&mut s, "SHOW transaction_isolation"), "repeatable read");
    execute(&mut s, "RESET default_transaction_isolation");
    assert_eq!(seen(&mut s, "SHOW transaction_isolation"), "read committed");

    // DateStyle / IoConfig reflected immediately in bind_context and run_exec.
    execute(&mut s, "SET DateStyle = 'SQL, DMY'");
    assert_eq!(seen(&mut s, "SELECT (DATE '2026-01-15')::text"), "15/01/2026");
    execute(&mut s, "BEGIN; SET LOCAL DateStyle = 'ISO, MDY'");
    assert_eq!(seen(&mut s, "SELECT (DATE '2026-01-15')::text"), "2026-01-15");
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SELECT (DATE '2026-01-15')::text"), "15/01/2026");

    // Rollback restores cached GUC state cleanly.
    execute(&mut s, "BEGIN; SET DateStyle = 'German, DMY'");
    assert_eq!(seen(&mut s, "SELECT (DATE '2026-01-15')::text"), "15.01.2026");
    execute(&mut s, "ROLLBACK");
    assert_eq!(seen(&mut s, "SELECT (DATE '2026-01-15')::text"), "15/01/2026");

    // transform_null_equals cached in bind_context.
    execute(&mut s, "SET transform_null_equals = on");
    assert_eq!(seen(&mut s, "SELECT (NULL = NULL)::text"), "true");
    execute(&mut s, "RESET transform_null_equals");
    assert_eq!(rows(&mut s, "SELECT NULL = NULL"), vec![vec![Datum::Null]]);
}

#[test]
fn fresh_session_pg_proc_limit_one_and_login_trigger_work() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let first = rows(&mut s, "SELECT proname FROM pg_proc LIMIT 1");
    assert_eq!(first.len(), 1);
    drop(s);

    // Connect a second fresh session directly and verify identical output.
    let mut s2 = db.session("main", SessionOptions::default()).unwrap();
    assert_eq!(rows(&mut s2, "SELECT proname FROM pg_proc LIMIT 1"), first);

    // Install a login event trigger and verify fresh connections still execute it.
    execute(&mut s2, "CREATE TABLE logins (id serial PRIMARY KEY, who text)");
    execute(
        &mut s2,
        "CREATE FUNCTION record_login() RETURNS event_trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO logins (who) VALUES (current_user); END $$",
    );
    execute(&mut s2, "CREATE EVENT TRIGGER tr_login ON login EXECUTE FUNCTION record_login()");
    drop(s2);

    let mut s3 = db.session("main", SessionOptions::default()).unwrap();
    assert_eq!(seen(&mut s3, "SELECT count(*) FROM logins"), "1");
}

#[test]
fn portal_fast_path_respects_params_ddl_and_force_custom_plan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pt (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO pt SELECT g, g * 10 FROM generate_series(1, 20) g");

    // Drive past custom plan threshold (5) so generic_plan is cached and reused by open_portal.
    s.parse("get_v", "SELECT v FROM pt WHERE id = $1", &[23]).unwrap();
    for i in 1..=7 {
        s.bind("", "get_v", &[], &[Some(i.to_string().into_bytes())], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some((i * 10).to_string().into_bytes())]]);
        s.sync().unwrap();
    }

    // force_custom_plan bypasses the generic-plan fast path accurately.
    execute(&mut s, "SET plan_cache_mode = force_custom_plan");
    s.bind("", "get_v", &[], &[Some(b"15".to_vec())], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"150".to_vec())]]);
    s.sync().unwrap();
    execute(&mut s, "RESET plan_cache_mode");

    // DROP TABLE invalidates the prepared statement and surfaces 42P01.
    execute(&mut s, "DROP TABLE pt");
    let err = s.bind("", "get_v", &[], &[Some(b"1".to_vec())], &[]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");
    s.sync().unwrap();
}

#[test]
fn single_row_pk_updates_preserve_locking_triggers_and_wide_assignments() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE upd (
            id int PRIMARY KEY,
            c1 int, c2 int, c3 int, c4 int, c5 int,
            c6 int, c7 int, c8 int, c9 int, c10 int DEFAULT 77
        )",
    );
    execute(&mut s, "INSERT INTO upd VALUES (1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)");

    // Non-key single-column update (inline SmallCols + known_mode = ForNoKeyUpdate).
    execute(&mut s, "UPDATE upd SET c1 = c1 + 100 WHERE id = 1");
    assert_eq!(seen(&mut s, "SELECT c1 FROM upd WHERE id = 1"), "101");

    // Wide assignment (>8 columns spills SmallCols to heap) including DEFAULT resolution.
    execute(
        &mut s,
        "UPDATE upd SET c1=11, c2=12, c3=13, c4=14, c5=15, c6=16, c7=17, c8=18, c9=19, c10=DEFAULT WHERE id = 1",
    );
    assert_eq!(
        rows(&mut s, "SELECT c1, c9, c10 FROM upd WHERE id = 1"),
        vec![vec![Datum::Int4(11), Datum::Int4(19), Datum::Int4(77)]]
    );

    // BEFORE UPDATE trigger modifying the primary key still takes the stronger key lock.
    execute(
        &mut s,
        "CREATE FUNCTION bump_pk() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.id := OLD.id + 100; RETURN NEW; END $$",
    );
    execute(&mut s, "CREATE TRIGGER tr_bump BEFORE UPDATE ON upd FOR EACH ROW EXECUTE FUNCTION bump_pk()");
    execute(&mut s, "UPDATE upd SET c1 = 22 WHERE id = 1");
    assert_eq!(seen(&mut s, "SELECT id FROM upd WHERE c1 = 22"), "101");
    execute(&mut s, "DROP TRIGGER tr_bump ON upd");

    // Concurrent row lock blocks non-key UPDATE cleanly until holder commits.
    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "SELECT id FROM upd WHERE id = 101 FOR UPDATE");
    let _ = while_waiting(&db, &["UPDATE upd SET c1 = 55 WHERE id = 101"], || {
        execute(&mut holder, "COMMIT");
    });
    assert_eq!(seen(&mut s, "SELECT c1 FROM upd WHERE id = 101"), "55");
}

#[test]
fn drop_create_bulk_insert_mvcc_and_sequence_crash_recovery() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/wave8_8a_seq.pga");
    let db = Database::create(
        path,
        OpenOptions {
            vfs: Some(vfs.clone() as Arc<dyn Vfs>),
            sync: SyncMode::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut w = session(&db, "main");
    let mut r = session(&db, "main");

    // DROP + CREATE + bulk serial INSERT cycle under explicit txn with MVCC snapshot isolation.
    execute(&mut w, "CREATE TABLE bulk_ser (id serial PRIMARY KEY, v int NOT NULL)");
    execute(&mut w, "INSERT INTO bulk_ser (v) SELECT generate_series(1, 500)");

    // Explicit-txn bulk INSERT + SAVEPOINT while concurrent RR reader holds snapshot (no DROP yet).
    execute(&mut r, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(seen(&mut r, "SELECT count(*) FROM bulk_ser"), "500");

    execute(&mut w, "BEGIN");
    execute(&mut w, "INSERT INTO bulk_ser (v) SELECT generate_series(501, 1500)");
    execute(&mut w, "SAVEPOINT sp");
    execute(&mut w, "INSERT INTO bulk_ser (v) SELECT generate_series(1501, 1700)");
    assert_eq!(seen(&mut w, "SELECT count(*) FROM bulk_ser"), "1700");
    execute(&mut w, "ROLLBACK TO SAVEPOINT sp");
    assert_eq!(seen(&mut w, "SELECT count(*) FROM bulk_ser"), "1500");
    execute(&mut w, "COMMIT");

    // Concurrent reader still sees its old snapshot until it commits.
    assert_eq!(seen(&mut r, "SELECT count(*) FROM bulk_ser"), "500");
    execute(&mut r, "COMMIT");
    assert_eq!(seen(&mut r, "SELECT count(*) FROM bulk_ser"), "1500");

    // Now that reader committed and released AccessShareLock, test DROP + CREATE + bulk serial INSERT cycle.
    execute(&mut w, "BEGIN");
    execute(&mut w, "DROP TABLE bulk_ser");
    execute(&mut w, "CREATE TABLE bulk_ser (id serial PRIMARY KEY, v int NOT NULL)");
    execute(&mut w, "INSERT INTO bulk_ser (v) SELECT generate_series(1, 1000)");
    execute(&mut w, "SAVEPOINT sp");
    execute(&mut w, "INSERT INTO bulk_ser (v) SELECT generate_series(1001, 1200)");
    assert_eq!(seen(&mut w, "SELECT count(*) FROM bulk_ser"), "1200");
    execute(&mut w, "ROLLBACK TO SAVEPOINT sp");
    assert_eq!(seen(&mut w, "SELECT count(*) FROM bulk_ser"), "1000");
    execute(&mut w, "COMMIT");

    assert_eq!(seen(&mut r, "SELECT count(*) FROM bulk_ser"), "1000");

    // Crash reopen preserves sequence durability (sequences are non-transactional across ROLLBACK TO).
    let last_before: i64 = seen(&mut w, "SELECT last_value FROM bulk_ser_id_seq").parse().unwrap();
    assert_eq!(last_before, 1200);
    drop(r);
    drop(w);
    drop(db);

    let reopened = Database::open(
        path,
        OpenOptions {
            vfs: Some(vfs as Arc<dyn Vfs>),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut rs = session(&reopened, "main");
    let next_after: i64 = seen(&mut rs, "SELECT nextval('bulk_ser_id_seq')").parse().unwrap();
    assert!(next_after > last_before, "expected nextval > {last_before}, got {next_after}");
    assert_eq!(seen(&mut rs, "SELECT count(*) FROM bulk_ser"), "1000");
    drop(rs);
    reopened.close().unwrap();
}
