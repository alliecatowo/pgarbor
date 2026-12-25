//! Wave 10 Lane 10B integration tests:
//! - Unnamed extended `Parse+Bind+Execute+Sync` caching & generic-plan reuse for parameterized DML
//!   (`UPDATE ... WHERE id = $1`, `INSERT ... RETURNING`, `UPDATE ... RETURNING`, `DELETE ... RETURNING`).
//! - Named prepared statement PG 18.7 `choose_custom_plan` transitions (5 custom runs, then generic
//!   when `generic_cost <= avg_custom_cost`) and `plan_cache_mode` overrides.
//! - GUC generation & placeholder invalidation parity across extended executions.
//! - `heap_space::updated` invariants across HOT updates, non-HOT updates, same-txn double updates,
//!   variable-length updates, `VACUUM`, `pg_relation_size`, `ctid`, and crash reopen.

use crate::support::{execute, rows, seen, session};
use pgarbor::{Database, OpenOptions, PortalStatus, SessionOptions};
use pgarbor_storage::{MemVfs, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::path::Path;
use std::sync::Arc;

#[test]
fn unnamed_extended_update_reuses_cached_generic_plan_and_invalidates() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE bench_accounts (id int PRIMARY KEY, b int NOT NULL)");
    execute(&mut s, "INSERT INTO bench_accounts SELECT g, 0 FROM generate_series(1, 200) g");

    let sql = "UPDATE bench_accounts SET b = b + 1 WHERE id = $1";
    let (h0, m0) = s.plan_cache_stats();
    for i in 1..=20 {
        s.parse("", sql, &[23]).expect("parse");
        s.bind("", "", &[], &[Some(((i % 200) + 1).to_string().into_bytes())], &[])
            .expect("bind");
        let out = s.execute("", 0).expect("execute");
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s.sync().expect("sync");
    }
    let (h1, m1) = s.plan_cache_stats();
    assert_eq!(m1 - m0, 1, "first unnamed Parse should miss");
    assert_eq!(h1 - h0, 19, "subsequent unnamed Parses should hit");
    assert_eq!(seen(&mut s, "SELECT sum(b) FROM bench_accounts"), "20");

    // DDL invalidates the cached statement and generic plan cleanly.
    execute(&mut s, "ALTER TABLE bench_accounts ADD COLUMN extra int DEFAULT 0");
    s.parse("", sql, &[23]).expect("parse after alter");
    s.bind("", "", &[], &[Some(b"1".to_vec())], &[]).expect("bind after alter");
    assert_eq!(
        s.execute("", 0).expect("exec after alter").status,
        PortalStatus::Complete { tag: "UPDATE 1".into() }
    );
    s.sync().expect("sync after alter");
    assert_eq!(seen(&mut s, "SELECT sum(b) FROM bench_accounts"), "21");

    // DROP TABLE surfaces 42P01 instead of serving a stale cached statement.
    execute(&mut s, "DROP TABLE bench_accounts");
    assert_eq!(s.parse("", sql, &[23]).unwrap_err().sqlstate.code(), "42P01");
    s.sync().expect("sync after err");
}

#[test]
fn unnamed_extended_dml_returning_and_suspension() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ret_t (id int PRIMARY KEY, v int NOT NULL)");

    let ins = "INSERT INTO ret_t VALUES ($1, $2) RETURNING id, v";
    for i in 1..=4 {
        s.parse("", ins, &[23, 23]).expect("parse ins");
        s.bind(
            "",
            "",
            &[],
            &[Some(i.to_string().into_bytes()), Some((i * 10).to_string().into_bytes())],
            &[],
        )
        .expect("bind ins");
        let out = s.execute("", 0).expect("exec ins");
        assert_eq!(
            out.rows,
            vec![vec![Some(i.to_string().into_bytes()), Some((i * 10).to_string().into_bytes())]]
        );
        s.sync().expect("sync ins");
    }

    // Multi-row UPDATE ... RETURNING suspended with max_rows = 1.
    let upd = "UPDATE ret_t SET v = v + $1 WHERE id <= $2 RETURNING id, v";
    for _ in 0..3 {
        s.parse("", upd, &[23, 23]).expect("parse upd");
        s.bind("", "", &[], &[Some(b"1".to_vec()), Some(b"2".to_vec())], &[]).expect("bind upd");
        let p1 = s.execute("", 1).expect("exec part 1");
        assert_eq!(p1.rows.len(), 1);
        assert_eq!(p1.status, PortalStatus::Suspended);
        let p2 = s.execute("", 0).expect("exec part 2");
        assert_eq!(p2.rows.len(), 1);
        assert_eq!(p2.status, PortalStatus::Complete { tag: "UPDATE 2".into() });
        s.sync().expect("sync upd");
    }
    assert_eq!(seen(&mut s, "SELECT sum(v) FROM ret_t WHERE id <= 2"), "36");

    let del = "DELETE FROM ret_t WHERE id = $1 RETURNING id";
    for i in 1..=3 {
        s.parse("", del, &[23]).expect("parse del");
        s.bind("", "", &[], &[Some(i.to_string().into_bytes())], &[]).expect("bind del");
        let out = s.execute("", 0).expect("exec del");
        assert_eq!(out.rows, vec![vec![Some(i.to_string().into_bytes())]]);
        s.sync().expect("sync del");
    }
    assert_eq!(seen(&mut s, "SELECT count(*) FROM ret_t"), "1");
}

#[test]
fn named_prepared_uses_generic_plan_after_five_custom_runs() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE pc_t (id int PRIMARY KEY, b int NOT NULL)");
    execute(&mut s, "INSERT INTO pc_t SELECT g, 0 FROM generate_series(1, 100) g");

    execute(&mut s, "PREPARE bump(int) AS UPDATE pc_t SET b = b + 1 WHERE id = $1");
    for i in 1..=5 {
        execute(&mut s, &format!("EXECUTE bump({i})"));
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT custom_plans, generic_plans FROM pg_prepared_statements WHERE name = 'bump'"
        ),
        vec![vec![Datum::Int8(5), Datum::Int8(0)]]
    );

    // 6th..8th executions evaluate generic_cost <= avg_custom_cost and switch to generic plan.
    for i in 6..=8 {
        execute(&mut s, &format!("EXECUTE bump({i})"));
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT custom_plans, generic_plans FROM pg_prepared_statements WHERE name = 'bump'"
        ),
        vec![vec![Datum::Int8(5), Datum::Int8(3)]]
    );
    assert_eq!(seen(&mut s, "SELECT sum(b) FROM pc_t"), "8");

    // force_custom_plan overrides auto mode.
    execute(&mut s, "SET plan_cache_mode = force_custom_plan");
    execute(&mut s, "EXECUTE bump(9)");
    assert_eq!(
        rows(
            &mut s,
            "SELECT custom_plans, generic_plans FROM pg_prepared_statements WHERE name = 'bump'"
        ),
        vec![vec![Datum::Int8(6), Datum::Int8(3)]]
    );
    execute(&mut s, "RESET plan_cache_mode");
}

#[test]
fn guc_generation_and_placeholders_stay_consistent_with_extended_cache() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE guc_ext (id int PRIMARY KEY, b int NOT NULL)");
    execute(&mut s, "INSERT INTO guc_ext VALUES (1, 0)");

    let sql = "UPDATE guc_ext SET b = b + 1 WHERE id = $1";
    for _ in 0..3 {
        s.parse("", sql, &[23]).expect("parse");
        s.bind("", "", &[], &[Some(b"1".to_vec())], &[]).expect("bind");
        s.execute("", 0).expect("exec");
        s.sync().expect("sync");
    }

    // Setting a custom placeholder keeps execution accurate and does not drop cached results.
    execute(&mut s, "SET custom.flag = 'enabled'");
    assert_eq!(seen(&mut s, "SHOW custom.flag"), "enabled");
    s.parse("", sql, &[23]).expect("parse with placeholder");
    s.bind("", "", &[], &[Some(b"1".to_vec())], &[]).expect("bind with placeholder");
    s.execute("", 0).expect("exec with placeholder");
    s.sync().expect("sync with placeholder");

    // Switching search_path inside an explicit transaction and rolling back restores visibility.
    execute(&mut s, "CREATE SCHEMA alt_ext; CREATE TABLE alt_ext.guc_ext (id int PRIMARY KEY, b int NOT NULL); INSERT INTO alt_ext.guc_ext VALUES (1, 100)");
    execute(&mut s, "BEGIN; SET LOCAL search_path = alt_ext");
    s.parse("", sql, &[23]).expect("parse alt");
    s.bind("", "", &[], &[Some(b"1".to_vec())], &[]).expect("bind alt");
    s.execute("", 0).expect("exec alt");
    s.sync().expect("sync alt");
    assert_eq!(seen(&mut s, "SELECT b FROM alt_ext.guc_ext WHERE id = 1"), "101");
    execute(&mut s, "ROLLBACK");

    assert_eq!(seen(&mut s, "SELECT b FROM public.guc_ext WHERE id = 1"), "4");
    assert_eq!(seen(&mut s, "SELECT b FROM alt_ext.guc_ext WHERE id = 1"), "100");
}

#[test]
fn heap_space_updates_preserve_vacuum_size_ctid_and_recovery() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/wave10_10b_heap.pga");
    let db = Database::create(
        path,
        OpenOptions {
            vfs: Some(vfs.clone() as Arc<dyn Vfs>),
            sync: SyncMode::Full,
            settings: vec![("autovacuum".into(), "off".into())],
            ..OpenOptions::default()
        },
    )
    .expect("create");
    {
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        execute(&mut s, "CREATE TABLE hs_t (id int PRIMARY KEY, b int NOT NULL, t text)");
        execute(&mut s, "CREATE INDEX hs_t_b_idx ON hs_t (b)");
        execute(&mut s, "INSERT INTO hs_t SELECT g, g, repeat('a', 16) FROM generate_series(1, 50) g");

        // Same-length HOT updates across multiple transactions stay on page 0.
        for _ in 0..10 {
            execute(&mut s, "UPDATE hs_t SET t = repeat('b', 16) WHERE id = 1");
        }
        assert_eq!(seen(&mut s, "SELECT pg_relation_size('hs_t')"), "8192");

        // Same-transaction double update + non-HOT indexed update + variable-length resize.
        execute(&mut s, "BEGIN");
        execute(&mut s, "UPDATE hs_t SET t = repeat('c', 16) WHERE id = 2");
        execute(&mut s, "UPDATE hs_t SET b = 999 WHERE id = 2");
        execute(&mut s, "UPDATE hs_t SET t = repeat('d', 40) WHERE id = 3");
        execute(&mut s, "COMMIT");

        assert_eq!(seen(&mut s, "SELECT b FROM hs_t WHERE id = 2"), "999");
        assert_eq!(seen(&mut s, "SELECT length(t) FROM hs_t WHERE id = 3"), "40");
        assert!(seen(&mut s, "SELECT n_dead_tup FROM pg_stat_user_tables WHERE relname = 'hs_t'")
            .parse::<i64>()
            .expect("n_dead_tup") >= 3);

        execute(&mut s, "VACUUM hs_t");
        assert_eq!(seen(&mut s, "SELECT n_dead_tup FROM pg_stat_user_tables WHERE relname = 'hs_t'"), "0");
        assert_eq!(seen(&mut s, "SELECT count(DISTINCT ctid::text) FROM hs_t"), "50");
        drop(s);
        db.close().expect("close");
    }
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
    .expect("reopen");
    let mut s = reopened.session("main", SessionOptions::default()).expect("session");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM hs_t"), "50");
    assert_eq!(seen(&mut s, "SELECT b FROM hs_t WHERE id = 2"), "999");
    assert_eq!(seen(&mut s, "SELECT t FROM hs_t WHERE id = 1"), "bbbbbbbbbbbbbbbb");
    drop(s);
    reopened.close().expect("close");
}
