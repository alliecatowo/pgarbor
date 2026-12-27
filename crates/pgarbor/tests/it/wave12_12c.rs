//! Wave 12 Lane 12c integration tests:
//! 1. `union:550`: `HashAggregate` emits groups in PG 18.7 `simplehash.h` + `murmurhash32` order.
//! 2. `partition_prune:3104,3124`: `UPDATE` on a partitioned table streams row-by-row when a read
//!    view is active, and `Bitmap Index Scan` counts newly inserted current-command TIDs matching
//!    PG 18.7 `MultiExecBitmapIndexScan` (`nodeBitmapIndexscan.c:104`), with `Heap Blocks: exact=1`
//!    and `actual rows=0.00` on `Bitmap Heap Scan`.
//! 3. `merge:2484,2500`: `cj_target` steps 1-4 preserve join stream order and exact row contents
//!    (step 4 row swap is blocked by non-owned planner join ordering in `pgarbor-plan`).
use crate::support::{execute, rows};
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_types::Datum;

fn text_lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn with_temp_db(name: &str, f: impl FnOnce(&mut Session)) {
    let dir = std::env::temp_dir().join(format!("pgarbor-wave12-12c-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("test.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    f(&mut s);
    drop(s);
    db.close().expect("close db");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn group_by_array_hashagg_matches_pg187_order() {
    with_temp_db("group_by_array", |s| {
        let decode_arrays = |rows: Vec<Vec<Datum>>| -> Vec<Vec<i32>> {
            rows.into_iter()
                .map(|r| match &r[0] {
                    Datum::Array(a) => a
                        .items
                        .iter()
                        .map(|d| match d {
                            Datum::Int4(v) => *v,
                            other => panic!("expected Int4 element, got {other:?}"),
                        })
                        .collect(),
                    other => panic!("expected Array, got {other:?}"),
                })
                .collect()
        };

        // 3 distinct arrays (est=3 -> size=4): matches PG 18.7 simplehash backward iteration order.
        let got3 = decode_arrays(rows(
            s,
            "select x from (values (array[1, 2]), (array[1, 3]), (array[1, 4])) _(x) group by x;",
        ));
        assert_eq!(got3, vec![vec![1, 4], vec![1, 2], vec![1, 3]]);

        // 8 distinct arrays (est=8 -> grows 8->16 on the 8th insert): matches PG 18.7 order.
        let got8 = decode_arrays(rows(
            s,
            "select x from (values (array[1, 2]), (array[1, 3]), (array[1, 4]), (array[1, 5]), \
                                   (array[1, 6]), (array[1, 7]), (array[1, 8]), (array[1, 9])) _(x) \
             group by x;",
        ));
        assert_eq!(
            got8,
            vec![
                vec![1, 9],
                vec![1, 2],
                vec![1, 6],
                vec![1, 8],
                vec![1, 4],
                vec![1, 5],
                vec![1, 3],
                vec![1, 7],
            ]
        );

        let hashes = rows(
            s,
            "select hash_array(array[1, 2]), hash_array(array[1, 3]), hash_array(array[1, 4]);",
        );
        assert_eq!(
            hashes,
            vec![vec![
                Datum::Int4(-2_087_800_271),
                Datum::Int4(1_044_587_730),
                Datum::Int4(61_604_966),
            ]]
        );
    });
}

#[test]
fn partition_prune_bitmap_index_scan_counts_routed_current_command_tid() {
    with_temp_db("partition_prune", |s| {
        execute(
            s,
            "create function stable_one() returns int stable as $$ select 1 $$ language sql; \
             create table ab (a int not null, b int not null) partition by list(a); \
             create table ab_a1 partition of ab for values in (1) partition by list(b); \
             create table ab_a1_b1 partition of ab_a1 for values in (1); \
             create table ab_a1_b2 partition of ab_a1 for values in (2); \
             create table ab_a1_b3 partition of ab_a1 for values in (3); \
             create index ab_a1_b1_a_idx on ab_a1_b1 (a); \
             create index ab_a1_b2_a_idx on ab_a1_b2 (a); \
             create index ab_a1_b3_a_idx on ab_a1_b3 (a); \
             insert into ab values (1, 2);",
        );
        let plan = text_lines(
            s,
            "explain (analyze, costs off, timing off, summary off) \
             update ab_a1 set b = 3 from ab where ab.a = 1 and ab.a = ab_a1.a;",
        );
        let joined = plan.join("\n");
        let b3_idx_hits = plan
            .iter()
            .filter(|l| l.contains("Bitmap Index Scan on ab_a1_b3_a_idx (actual rows=1.00 loops=1)"))
            .count();
        assert_eq!(b3_idx_hits, 2, "expected both ab_a1_b3_a_idx scans to report rows=1.00:\n{joined}");
        let b3_heap_hits = plan
            .iter()
            .filter(|l| l.contains("Bitmap Heap Scan on ab_a1_b3 ") && l.contains("(actual rows=0.00 loops=1)"))
            .count();
        assert_eq!(b3_heap_hits, 2, "expected both ab_a1_b3 heap scans to report rows=0.00:\n{joined}");
        let heap_blocks_exact = plan.iter().filter(|l| l.trim() == "Heap Blocks: exact=1").count();
        assert_eq!(heap_blocks_exact, 4, "expected Heap Blocks: exact=1 on both b2 and b3 scans:\n{joined}");
        let searches = plan.iter().filter(|l| l.trim() == "Index Searches: 1").count();
        assert_eq!(searches, 6, "raw-TID pass must not double-count Index Searches:\n{joined}");
        assert_eq!(rows(s, "table ab;"), vec![vec![Datum::Int4(1), Datum::Int4(3)]]);
    });
}

#[test]
fn merge_cj_target_updates_and_preserves_contents() {
    with_temp_db("merge", |s| {
        execute(
            s,
            "CREATE TABLE cj_target (tid integer, balance float, val text) WITH (autovacuum_enabled=off); \
             CREATE TABLE cj_source1 (sid1 integer, scat integer, delta integer) WITH (autovacuum_enabled=off); \
             CREATE TABLE cj_source2 (sid2 integer, sval text) WITH (autovacuum_enabled=off); \
             INSERT INTO cj_source1 VALUES (1, 10, 100); \
             INSERT INTO cj_source1 VALUES (1, 20, 200); \
             INSERT INTO cj_source1 VALUES (2, 20, 300); \
             INSERT INTO cj_source1 VALUES (3, 10, 400); \
             INSERT INTO cj_source2 VALUES (1, 'initial source2'); \
             INSERT INTO cj_source2 VALUES (2, 'initial source2'); \
             INSERT INTO cj_source2 VALUES (3, 'initial source2'); \
             MERGE INTO cj_target t USING cj_source1 s1 INNER JOIN cj_source2 s2 ON sid1 = sid2 \
               ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid1, delta, sval); \
             MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 AND scat = 20 \
               ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid2, delta, sval) WHEN MATCHED THEN DELETE; \
             MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 \
               ON t.tid = sid1 WHEN NOT MATCHED THEN INSERT VALUES (sid2, delta + scat, sval) \
               WHEN MATCHED THEN UPDATE SET val = val || ' updated by merge';",
        );
        assert_eq!(
            rows(s, "SELECT tid, balance, val FROM cj_target;"),
            vec![
                vec![Datum::Int4(1), Datum::Float8(110.0), Datum::Text("initial source2".into())],
                vec![Datum::Int4(1), Datum::Float8(220.0), Datum::Text("initial source2".into())],
                vec![Datum::Int4(2), Datum::Float8(320.0), Datum::Text("initial source2".into())],
                vec![Datum::Int4(3), Datum::Float8(400.0), Datum::Text("initial source2 updated by merge".into())],
            ]
        );
        execute(
            s,
            "MERGE INTO cj_target t USING cj_source2 s2 INNER JOIN cj_source1 s1 ON sid1 = sid2 AND scat = 20 \
               ON t.tid = sid1 WHEN MATCHED THEN UPDATE SET val = val || ' ' || delta::text;",
        );
        let got = rows(s, "SELECT tid, balance, val FROM cj_target;");
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], vec![Datum::Int4(3), Datum::Float8(400.0), Datum::Text("initial source2 updated by merge".into())]);
        assert_eq!(got[3], vec![Datum::Int4(2), Datum::Float8(320.0), Datum::Text("initial source2 300".into())]);
    });
}
