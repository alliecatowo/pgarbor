//! Wave 13 Lane 13H: join binder errors (`join:10828,10851,10870`) and self-join elimination
//! alignment (`join:8985,9214`).
use crate::support;
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_common::PgError;
use support::{execute, seen, session};

fn execute_err(s: &mut Session, sql: &str) -> PgError {
    s.simple_query(sql).expect_err(sql)
}

#[test]
fn join_10828_ambiguous_and_duplicate_table_references() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE int4_tbl(f1 int4); CREATE TABLE int8_tbl(q1 int8, q2 int8);");

    let err = execute_err(
        s,
        "select * from\n  int8_tbl x cross join (int4_tbl x cross join lateral (select x.f1) ss);",
    );
    assert_eq!(err.sqlstate.code(), "42P09");
    assert_eq!(err.message, "table reference \"x\" is ambiguous");
    assert!(err.position.is_some());

    let err = execute_err(
        s,
        "select * from int8_tbl x, (int4_tbl x cross join lateral (select x.f1) ss);",
    );
    assert_eq!(err.sqlstate.code(), "42P09");
    assert_eq!(err.message, "table reference \"x\" is ambiguous");

    let err = execute_err(
        s,
        "select * from int8_tbl x cross join (int4_tbl x cross join int4_tbl y);",
    );
    assert_eq!(err.sqlstate.code(), "42712");
    assert_eq!(err.message, "table name \"x\" specified more than once");
}

#[test]
fn join_10851_10870_update_delete_lateral_target_reference() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(
        s,
        "CREATE TABLE int4_tbl(f1 int4); INSERT INTO int4_tbl VALUES (1), (2); CREATE TEMP TABLE xx1 AS SELECT f1 AS x1, -f1 AS x2 FROM int4_tbl;",
    );

    for sql in [
        "update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = x1) ss;",
        "update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = xx1.x1) ss;",
        "delete from xx1 using lateral (select * from int4_tbl where f1 = x1) ss;",
        "delete from xx1 using lateral (select * from int4_tbl where f1 = xx1.x1) ss;",
    ] {
        let err = execute_err(s, sql);
        assert_eq!(err.sqlstate.code(), "42P10", "{sql}");
        assert_eq!(err.message, "invalid reference to FROM-clause entry for table \"xx1\"", "{sql}");
        assert_eq!(
            err.hint.as_deref(),
            Some("There is an entry for table \"xx1\", but it cannot be referenced from this part of the query."),
            "{sql}"
        );
        assert!(err.detail.is_none(), "{sql}");
    }

    let err = execute_err(s, "update xx1 set x2 = f1 from (select * from int4_tbl where f1 = x1) ss;");
    assert_eq!(err.sqlstate.code(), "42703");
    assert_eq!(err.message, "column \"x1\" does not exist");
    assert_eq!(
        err.detail.as_deref(),
        Some("There is a column named \"x1\" in table \"xx1\", but it cannot be referenced from this part of the query.")
    );
}

#[test]
fn join_8985_and_9214_self_join_plans() {
    let dir = std::env::temp_dir().join(format!("pgarbor_wave13_13h_{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    let db = Database::create(&dir, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE sl(a int, b int, c int, bool_col boolean); \
         CREATE UNIQUE INDEX ON sl(a, b); \
         CREATE TABLE tbl_phv(x int, y int PRIMARY KEY); \
         CREATE INDEX tbl_phv_idx ON tbl_phv(x); \
         INSERT INTO tbl_phv (x, y) SELECT gs, gs FROM generate_series(1, 100) AS gs; \
         ANALYZE tbl_phv; \
         SET enable_hashjoin = off; \
         SET enable_mergejoin = off;",
    );

    let sl_plan = seen(
        &mut s,
        "EXPLAIN (COSTS OFF) \
         SELECT 1 AS c1 FROM sl sl1 LEFT JOIN (sl AS sl2 NATURAL JOIN sl AS sl3) \
           ON sl2.bool_col LEFT JOIN sl AS sl4 ON sl2.bool_col;",
    );
    assert!(
        sl_plan.contains("Filter: ((a IS NOT NULL) AND (b IS NOT NULL) AND (c IS NOT NULL) AND (bool_col IS NOT NULL) AND bool_col)"),
        "sl_plan:\n{sl_plan}"
    );

    let phv_plan = seen(
        &mut s,
        "EXPLAIN (COSTS OFF, VERBOSE) \
         SELECT 1 FROM tbl_phv t1 LEFT JOIN \
           (SELECT 1 extra, x, y FROM tbl_phv tl) t3 JOIN \
             (SELECT y FROM tbl_phv tr) t4 \
           ON t4.y = t3.y \
         ON true WHERE t3.extra IS NOT NULL AND t3.x = t1.x % 2;",
    );
    assert!(phv_plan.contains("Index Only Scan using tbl_phv_idx on public.tbl_phv tr"), "phv_plan:\n{phv_plan}");
    assert!(phv_plan.contains("Output: tr.x"), "phv_plan:\n{phv_plan}");
    assert!(!phv_plan.contains("Output: tr.x, tr.y"), "phv_plan:\n{phv_plan}");

    drop(s);
    db.close().unwrap();
    drop(db);
    let _ = std::fs::remove_file(&dir);
}
