//! Integration tests for Wave 20 Lane 1 (`wave-20-ctas-prune`):
//! - Concurrent DDL + `CREATE TABLE AS` (`groupingsets:2190` catalog retry race in READ COMMITTED).
//! - `partition_prune:2082` (`unknownEqFalse` in `SubPlanRef` / `AlternativeSubPlan` placement).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;

use crate::support::{execute, explain_first_col_text, rows};

#[test]
fn ctas_cube_retries_cleanly_under_concurrent_ddl() {
    let db = Arc::new(Database::in_memory().expect("database"));
    let mut main = db.session("main", SessionOptions::default()).expect("main session");
    execute(
        &mut main,
        "CREATE TABLE gs_data_1 AS \
         SELECT g%1000 AS g1000, g%100 AS g100, g%10 AS g10, g \
         FROM generate_series(0, 1999) g",
    );
    execute(&mut main, "ANALYZE gs_data_1");
    execute(&mut main, "SET work_mem = '64kB'");
    execute(&mut main, "SET enable_sort = true");
    execute(&mut main, "SET enable_hashagg = false");

    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = Vec::new();
    for worker_id in 0..4 {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        writers.push(thread::spawn(move || {
            let mut s = db.session("main", SessionOptions::default()).expect("writer session");
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let tbl = format!("conc_ddl_{worker_id}_{i}");
                if s.simple_query(&format!("CREATE TABLE {tbl}(x int)")).is_ok() {
                    let _ = s.simple_query(&format!("ALTER TABLE {tbl} ADD COLUMN y int"));
                    let _ = s.simple_query(&format!("DROP TABLE {tbl}"));
                }
                i += 1;
            }
            i
        }));
    }

    // Give DDL writers a head start so the catalog version is churning continuously.
    thread::sleep(std::time::Duration::from_millis(20));

    let res = main.simple_query(
        "CREATE TABLE gs_group_1 AS \
         SELECT g100, g10, sum(g::numeric), count(*), max(g::text) \
         FROM gs_data_1 GROUP BY CUBE (g1000, g100, g10)",
    );
    stop.store(true, Ordering::Relaxed);
    for h in writers {
        let _ = h.join().expect("ddl writer thread panicked");
    }

    let out = res.expect("CTAS must succeed without surfacing concurrent catalog change error");
    assert!(!out.is_empty());
    let cnt = rows(&mut main, "SELECT count(*) FROM gs_group_1");
    assert_eq!(cnt.len(), 1);
    assert!(matches!(cnt[0][0], Datum::Int8(n) if n > 0), "expected rows in gs_group_1, got {cnt:?}");
}

#[test]
fn ctas_does_not_see_newly_created_table_in_own_query() {
    let (_db, mut s) = crate::support::open_main();
    execute(
        &mut s,
        "CREATE TABLE self_vis AS \
         SELECT count(*)::int AS c FROM pg_class WHERE relname = 'self_vis'",
    );
    assert_eq!(rows(&mut s, "SELECT c FROM self_vis"), vec![vec![Datum::Int4(0)]]);
}

#[test]
fn partition_prune_2082_unknown_eq_false_plan_and_semantics() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE int4_tbl (f1 int4)");
    execute(
        &mut s,
        "INSERT INTO int4_tbl VALUES (0), (123456), (-123456), (2147483647), (-2147483647)",
    );
    execute(&mut s, "CREATE TABLE asptab (id int primary key) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TABLE asptab0 PARTITION OF asptab FOR VALUES FROM (0) TO (1)");
    execute(&mut s, "CREATE TABLE asptab1 PARTITION OF asptab FOR VALUES FROM (1) TO (2)");

    let query = "SELECT * FROM \
        (SELECT EXISTS (SELECT 1 FROM int4_tbl tinner WHERE f1 = touter.f1) AS b \
         FROM int4_tbl touter) ss, \
        asptab \
        WHERE asptab.id > ss.b::int";
    let plan = explain_first_col_text(&mut s, &format!("EXPLAIN (COSTS OFF) {query}"));
    assert!(plan.contains("Index Only Scan using asptab0_pkey"), "plan:\n{plan}");
    assert!(plan.contains("Index Only Scan using asptab1_pkey"), "plan:\n{plan}");
    assert!(plan.contains("SubPlan 2"), "expected SubPlan 2 on Nested Loop:\n{plan}");
    assert!(plan.contains("SubPlan 3"), "expected SubPlan 3 on Append:\n{plan}");
    assert!(plan.contains("SubPlan 4"), "expected SubPlan 4 on asptab0:\n{plan}");
    assert!(rows(&mut s, query).is_empty());

    // Verify unknownEqFalse semantics when EXISTS is converted to hashed ANY with NULLs
    // outside a top-level WHERE qual (SELECT target list and NOT EXISTS).
    execute(&mut s, "CREATE TABLE uef_a (id int)");
    execute(&mut s, "CREATE TABLE uef_b (id int)");
    execute(
        &mut s,
        "INSERT INTO uef_a SELECT g FROM generate_series(1, 50) g UNION ALL SELECT NULL",
    );
    execute(
        &mut s,
        "INSERT INTO uef_b SELECT g FROM generate_series(1, 25) g UNION ALL SELECT NULL",
    );
    let uef_plan = explain_first_col_text(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT EXISTS (SELECT 1 FROM uef_b WHERE uef_b.id = uef_a.id) FROM uef_a",
    );
    assert!(uef_plan.contains("hashed SubPlan"), "expected target-list EXISTS to convert to hashed ANY:\n{uef_plan}");
    let res = rows(
        &mut s,
        "SELECT EXISTS (SELECT 1 FROM uef_b WHERE uef_b.id = uef_a.id) AS e \
         FROM uef_a WHERE uef_a.id IS NULL",
    );
    assert_eq!(res, vec![vec![Datum::Bool(false)]]);
    let res2 = rows(
        &mut s,
        "SELECT count(*) FROM uef_a \
         WHERE (EXISTS (SELECT 1 FROM uef_b WHERE uef_b.id = uef_a.id)) IS FALSE",
    );
    assert_eq!(res2, vec![vec![Datum::Int8(26)]]);
    let res3 = rows(
        &mut s,
        "SELECT count(*) FROM uef_a \
         WHERE NOT EXISTS (SELECT 1 FROM uef_b WHERE uef_b.id = uef_a.id)",
    );
    assert_eq!(res3, vec![vec![Datum::Int8(26)]]);
}
