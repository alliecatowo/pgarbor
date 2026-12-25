//! Integration tests for Wave 12 Lane 12G:
//! - Immutable PL/pgSQL plan-time evaluation via `context::install_plpgsql_evaluator` +
//!   `ctx_build.rs` + `simplify.rs` (constant folding, strict NULL, error deferral, volatility guard,
//!   and fail-closed handling when an immutable function reads a relation).
//! - `partition_prune:2082` query 2: `null::int in (select f1 from int4_tbl)` prints
//!   `(ANY NULL::boolean)` with unhashed `Materialize` and evaluates correctly on empty and
//!   non-empty subqueries.
//! - `join:8666`: self-join elimination matches PG 18.7 `relation_has_unique_index_ext` +
//!   `match_unique_clauses` index ordering on `sj(a unique, b, c unique)` + `sj_temp_idx1(a, b, c)`.

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;

fn plan_text(s: &mut pgarbor::Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn plpgsql_immutable_constant_folding_and_guards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave12_12g_plpgsql.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(
        &mut s,
        "CREATE FUNCTION f_imm_int4(i int) RETURNS int AS $$ BEGIN RETURN i + 10; END; $$ LANGUAGE plpgsql IMMUTABLE",
    );
    execute(
        &mut s,
        "CREATE FUNCTION f_imm_strict(i int) RETURNS int AS $$ BEGIN RETURN i; END; $$ LANGUAGE plpgsql IMMUTABLE STRICT",
    );
    execute(
        &mut s,
        "CREATE FUNCTION f_stable_int4(i int) RETURNS int AS $$ BEGIN RETURN i + 10; END; $$ LANGUAGE plpgsql STABLE",
    );
    execute(
        &mut s,
        "CREATE FUNCTION f_imm_err(i int) RETURNS int AS $$ BEGIN RAISE EXCEPTION 'boom %', i; END; $$ LANGUAGE plpgsql IMMUTABLE",
    );
    execute(
        &mut s,
        "CREATE FUNCTION f_imm_reads_table() RETURNS int AS $$ DECLARE v int; BEGIN SELECT count(*) INTO v FROM t; RETURN v; END; $$ LANGUAGE plpgsql IMMUTABLE",
    );

    let p_imm = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = f_imm_int4(1)");
    assert!(p_imm.contains("Filter: (a = 11)"), "expected folded constant in:\n{p_imm}");

    let p_null = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = f_imm_strict(NULL)");
    assert!(p_null.contains("One-Time Filter: false"), "expected strict NULL fold in:\n{p_null}");

    let p_stable = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = f_stable_int4(1)");
    assert!(p_stable.contains("f_stable_int4(1)"), "stable function must not fold:\n{p_stable}");

    let p_err = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = f_imm_err(1)");
    assert!(p_err.contains("f_imm_err(1)"), "erroring function must defer to runtime:\n{p_err}");
    let err = s.simple_query("SELECT a FROM t WHERE a = f_imm_err(1)").expect_err("runtime error");
    assert!(err.message.contains("boom 1"), "unexpected error: {err:?}");

    let p_tbl = plan_text(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a = f_imm_reads_table()");
    assert!(p_tbl.contains("f_imm_reads_table()"), "table-reading function must fail closed to runtime:\n{p_tbl}");
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE a = f_imm_reads_table()"), vec![vec![Datum::Int4(2)]]);

    // `plpgsql:4262`: an IMMUTABLE STRICT function that emits a NOTICE must defer to runtime.
    execute(
        &mut s,
        "CREATE FUNCTION f_imm_notice(i int) RETURNS int AS $$ BEGIN RAISE NOTICE 'non-variadic function called'; RETURN i; END; $$ LANGUAGE plpgsql IMMUTABLE STRICT",
    );
    let res = s.simple_query("SELECT f_imm_notice(10)").expect("notice query");
    let notices: Vec<&str> = res.iter().flat_map(|o| &o.notices).map(|n| n.message.as_str()).collect();
    assert!(
        notices.iter().any(|m| m.contains("non-variadic function called")),
        "expected NOTICE from f_imm_notice(10), got {notices:?}"
    );

    drop(s);
    db.close().expect("close");
    drop(db);
}

#[test]
fn partition_prune_null_in_subplan_materializes_and_prints_null_boolean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave12_12g_null_in.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE int4_tbl (f1 int)");
    execute(&mut s, "CREATE TABLE asptab (id int PRIMARY KEY) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TABLE asptab0 PARTITION OF asptab FOR VALUES FROM (0) TO (1)");
    execute(&mut s, "CREATE TABLE asptab1 PARTITION OF asptab FOR VALUES FROM (1) TO (2)");
    execute(&mut s, "INSERT INTO asptab VALUES (0), (1)");

    let plan = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM asptab WHERE id = (null::int IN (SELECT f1 FROM int4_tbl))::int",
    );
    assert!(plan.contains("(ANY NULL::boolean)"), "missing (ANY NULL::boolean):\n{plan}");
    assert!(plan.contains("Materialize"), "missing Materialize:\n{plan}");
    assert!(!plan.contains("hashed SubPlan"), "unexpected hashed SubPlan:\n{plan}");

    // Empty subquery: NULL IN () is false -> false::int = 0 -> returns row (0).
    assert_eq!(
        rows(&mut s, "SELECT * FROM asptab WHERE id = (null::int IN (SELECT f1 FROM int4_tbl))::int"),
        vec![vec![Datum::Int4(0)]]
    );
    // Non-empty subquery: NULL IN (1) is NULL -> 0 rows.
    execute(&mut s, "INSERT INTO int4_tbl VALUES (1)");
    assert!(rows(&mut s, "SELECT * FROM asptab WHERE id = (null::int IN (SELECT f1 FROM int4_tbl))::int").is_empty());
    // Verify NULL::int IN (empty) evaluates to false directly.
    assert_eq!(
        rows(&mut s, "SELECT null::int IN (SELECT f1 FROM int4_tbl WHERE false)"),
        vec![vec![Datum::Bool(false)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT null::int IN (SELECT f1 FROM int4_tbl)"),
        vec![vec![Datum::Null]]
    );

    drop(s);
    db.close().expect("close");
    drop(db);
}

#[test]
fn self_join_elimination_matches_pg18_on_sj_temp_idx1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wave12_12g_sje.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sj (a int UNIQUE, b int, c int UNIQUE)");
    execute(&mut s, "INSERT INTO sj VALUES (1, NULL, 2), (NULL, 2, NULL), (2, 1, 1)");
    execute(&mut s, "CREATE UNIQUE INDEX sj_temp_idx1 ON sj(a, b, c)");

    let keep = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
    );
    assert!(keep.contains("Nested Loop"), "expected self-join preserved:\n{keep}");
    assert!(!keep.contains("One-Time Filter: false"), "unexpected over-elimination:\n{keep}");

    let drop_sj = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND j1.a = 2 AND j1.c = 3 AND j2.a = 2 AND 3 = j2.c",
    );
    assert!(!drop_sj.contains("Nested Loop"), "expected self-join eliminated:\n{drop_sj}");

    execute(&mut s, "DROP INDEX sj_temp_idx1");
    let without_idx = plan_text(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
    );
    assert!(without_idx.contains("One-Time Filter: false"), "expected elimination without sj_temp_idx1:\n{without_idx}");

    drop(s);
    db.close().expect("close");
    drop(db);
}
