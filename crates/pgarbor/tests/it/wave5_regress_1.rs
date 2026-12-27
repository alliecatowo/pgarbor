//! Targeted regression tests for Wave 5B (`privileges`, `sqljson`, `create_view`, `sysviews`).
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;
use std::sync::{Arc, Mutex};

#[test]
fn privileges_natural_join_checks_left_table_first() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r_priv_u4 LOGIN");
    execute(&mut s, "CREATE TABLE atest5 (one int, two int unique, three int, four int unique)");
    execute(&mut s, "CREATE TABLE atest6 (one int, two int, blue int)");
    execute(&mut s, "ALTER TABLE atest6 ADD COLUMN three int");
    execute(&mut s, "GRANT SELECT (one) ON atest5 TO r_priv_u4");
    execute(&mut s, "GRANT SELECT (one, two, blue) ON atest6 TO r_priv_u4");
    execute(&mut s, "SET SESSION AUTHORIZATION r_priv_u4");
    let err = s.simple_query("SELECT one FROM atest5 NATURAL JOIN atest6").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "permission denied for table atest5");
}

#[test]
fn privileges_create_index_checks_expression_result_type_usage() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r_idx_u LOGIN");
    execute(&mut s, "GRANT CREATE ON SCHEMA public TO r_idx_u");
    execute(&mut s, "CREATE TYPE priv_testtype1 AS (a int, b text)");
    execute(&mut s, "REVOKE USAGE ON TYPE priv_testtype1 FROM PUBLIC");
    execute(
        &mut s,
        "CREATE FUNCTION cons_priv_testtype1(a int, b text) RETURNS priv_testtype1 LANGUAGE SQL AS $$ SELECT ROW(a, b)::priv_testtype1 $$",
    );
    execute(&mut s, "SET SESSION AUTHORIZATION r_idx_u");
    execute(&mut s, "CREATE TABLE test_tbl_with_idx (c int, d text)");
    let err = s
        .simple_query("CREATE INDEX ON test_tbl_with_idx ((cons_priv_testtype1(c, d)))")
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "permission denied for type public.priv_testtype1");
}

#[test]
fn privileges_refresh_matview_concurrently_runs_predicate_fold_in_sro() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r_sro_u LOGIN");
    execute(&mut s, "GRANT CREATE ON SCHEMA public TO r_sro_u");
    execute(
        &mut s,
        "CREATE FUNCTION unwanted_grant() RETURNS void LANGUAGE sql AS $$ CREATE TEMP TABLE sro_tmp(x int) $$",
    );
    execute(&mut s, "SET SESSION AUTHORIZATION r_sro_u");
    execute(
        &mut s,
        "CREATE FUNCTION unwanted_grant_nofail(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM public.unwanted_grant();
             RAISE WARNING 'owned';
             RETURN 1;
         EXCEPTION WHEN OTHERS THEN
             RETURN 2;
         END$$",
    );
    execute(&mut s, "CREATE MATERIALIZED VIEW sro_index_mv AS SELECT 1 AS c");
    execute(&mut s, "CREATE UNIQUE INDEX ON sro_index_mv (c) WHERE unwanted_grant_nofail(1) > 0");
    execute(&mut s, "RESET SESSION AUTHORIZATION");
    let out = s.simple_query("REFRESH MATERIALIZED VIEW CONCURRENTLY sro_index_mv").expect("refresh");
    assert!(
        out.iter().flat_map(|o| &o.notices).all(|n| !n.message.contains("owned")),
        "unexpected WARNING: owned in {:?}",
        out.iter().flat_map(|o| &o.notices).collect::<Vec<_>>()
    );
}

#[test]
fn sqljson_explain_result_includes_resjunk_sort_key() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    let plan: Vec<String> = rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT i % 2 AS g,
                JSON_ARRAYAGG(i RETURNING text) || random()::text AS ja
         FROM generate_series(1, 3) i
         GROUP BY i % 2
         ORDER BY count(*)",
    )
    .into_iter()
    .map(|r| r[0].as_str().unwrap_or_default().to_string())
    .collect();
    let joined = plan.join("\n");
    let output_line = plan.iter().find(|l| l.trim_start().starts_with("Output:")).expect("Output line");
    assert!(
        output_line.contains("(count(*))"),
        "expected resjunk (count(*)) in Result Output, got:\n{joined}"
    );
}

#[test]
fn create_view_tt14v_and_natural_left_join_on_true() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");

    // NATURAL LEFT JOIN with no common columns prints ON TRUE.
    execute(&mut s, "CREATE TABLE tt5 (a int, b int, cc int)");
    execute(&mut s, "CREATE TABLE tt6 (c int, d int)");
    execute(&mut s, "CREATE VIEW tt22v AS SELECT * FROM tt5 NATURAL LEFT JOIN tt6");
    let def = rows(&mut s, "SELECT pg_get_viewdef('tt22v', true)");
    assert!(
        def[0][0].as_str().is_some_and(|t| t.contains("LEFT JOIN tt6 ON TRUE;")),
        "got: {:?}",
        def[0][0]
    );

    // Dropped composite column prints t.f3 in EXPLAIN VERBOSE.
    execute(&mut s, "CREATE TABLE tt14t (f1 text, f2 text, f3 text, f4 text)");
    execute(&mut s, "INSERT INTO tt14t VALUES ('foo', 'bar', 'baz', '42')");
    execute(&mut s, "ALTER TABLE tt14t DROP COLUMN f2");
    execute(
        &mut s,
        "CREATE FUNCTION tt14f() RETURNS SETOF tt14t AS $$
         DECLARE rec1 record;
         BEGIN
             FOR rec1 IN SELECT * FROM tt14t LOOP
                 RETURN NEXT rec1;
             END LOOP;
         END;
         $$ LANGUAGE plpgsql",
    );
    execute(&mut s, "CREATE VIEW tt14v AS SELECT t.* FROM tt14f() t");

    execute(&mut s, "BEGIN");
    execute(
        &mut s,
        "DELETE FROM pg_depend WHERE objid = (SELECT oid FROM pg_rewrite WHERE ev_class = 'tt14v'::regclass AND rulename = '_RETURN') AND refobjsubid = 3",
    );
    execute(&mut s, "ALTER TABLE tt14t DROP COLUMN f3");
    let explain: Vec<String> = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM tt14v")
        .into_iter()
        .map(|r| r[0].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        explain.iter().any(|l| l.contains("Output: t.f1, t.f3, t.f4")),
        "expected Output: t.f1, t.f3, t.f4, got:\n{}",
        explain.join("\n")
    );
    execute(&mut s, "ROLLBACK");

    // Retyped composite column returns 42804 with PG detail.
    execute(&mut s, "BEGIN");
    execute(
        &mut s,
        "DELETE FROM pg_depend WHERE objid = (SELECT oid FROM pg_rewrite WHERE ev_class = 'tt14v'::regclass AND rulename = '_RETURN') AND refobjsubid = 4",
    );
    execute(&mut s, "ALTER TABLE tt14t ALTER COLUMN f4 TYPE integer USING f4::integer");
    let err = s.simple_query("SELECT * FROM tt14v").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42804", "err={err:?}");
    assert_eq!(err.message, "attribute 4 of type record has wrong type");
    assert_eq!(err.detail.as_deref(), Some("Table has type integer, but query expects text."));
    execute(&mut s, "ROLLBACK");
}

#[test]
fn sysviews_memory_contexts_and_hba_file_rules() {
    let db = Database::in_memory().expect("db");
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    db.on_server_log(move |m| sink.lock().unwrap().push(m.to_string()));
    let mut s = session(&db, "main");

    // TopMemoryContext is AllocSet.
    assert_eq!(
        rows(
            &mut s,
            "SELECT type, name, ident, level, total_bytes >= free_bytes FROM pg_backend_memory_contexts WHERE level = 1"
        ),
        vec![vec![
            Datum::text("AllocSet"),
            Datum::text("TopMemoryContext"),
            Datum::Null,
            Datum::Int4(1),
            Datum::Bool(true),
        ]]
    );

    // Caller tuples is a Bump context while cursor holds an active sort.
    execute(&mut s, "BEGIN");
    execute(
        &mut s,
        "DECLARE cur CURSOR FOR SELECT left(a, 10), b
         FROM (VALUES (repeat('a', 512 * 1024), 1), (repeat('b', 512), 2)) v(a, b)
         ORDER BY v.a DESC",
    );
    execute(&mut s, "FETCH 1 FROM cur");
    assert_eq!(
        rows(
            &mut s,
            "SELECT type, name, total_bytes > 0, total_nblocks, free_bytes > 0, free_chunks
             FROM pg_backend_memory_contexts WHERE name = 'Caller tuples'"
        ),
        vec![vec![
            Datum::text("Bump"),
            Datum::text("Caller tuples"),
            Datum::Bool(true),
            Datum::Int8(2),
            Datum::Bool(true),
            Datum::Int8(0),
        ]]
    );
    execute(&mut s, "ROLLBACK");

    // CacheMemoryContext has children via 1-based path[level].
    assert_eq!(
        rows(
            &mut s,
            "WITH contexts AS (SELECT * FROM pg_backend_memory_contexts)
             SELECT count(*) > 1
             FROM contexts c1, contexts c2
             WHERE c2.name = 'CacheMemoryContext'
               AND c1.path[c2.level] = c2.path[c2.level]"
        ),
        vec![vec![Datum::Bool(true)]]
    );

    // pg_hba_file_rules has default rules with no errors.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) > 0 AS ok, count(*) FILTER (WHERE error IS NOT NULL) = 0 AS no_err
             FROM pg_hba_file_rules"
        ),
        vec![vec![Datum::Bool(true), Datum::Bool(true)]]
    );
}
