//! EXPLAIN shows what planning and the nodes used.
use crate::support;
use support::*;

#[test]
fn explain_shows_planning_memory_and_buffers_without_analyze() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7: `Result`, `Planning:`, `  Memory: used=NkB  allocated=NkB`.
    let run = |sql: &str| {
        let out = c.run(&["exec", path(&c.db), "-c", sql]);
        code(&out, 0);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let memory = run("EXPLAIN (MEMORY, COSTS OFF) SELECT 1");
    assert!(memory.contains("Planning:") && memory.contains("  Memory: used="), "{memory}");
    assert!(!memory.contains("used=0kB  allocated=0kB"), "{memory}");
    // Without ANALYZE the other formats still list the counts, all zero for a node.
    let json = run("EXPLAIN (BUFFERS, COSTS OFF, FORMAT JSON) SELECT 1");
    assert_eq!(json.matches("\"Shared Hit Blocks\": 0").count(), 2, "{json}");
    let timed = run("SET track_io_timing = on; EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1");
    assert!(timed.contains("\"Shared I/O Read Time\": 0.000"), "{timed}");
}

#[test]
fn a_scan_counts_the_pages_of_its_table_and_index() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7: a scanned table and a searched index have asked for pages; a table without an
    // index has NULL in the index columns.
    let script = "CREATE TABLE io(a int PRIMARY KEY, b text); CREATE TABLE io_plain(a int);
        INSERT INTO io SELECT g, repeat('x', 100) FROM generate_series(1, 2000) g;
        SELECT count(*) FROM io; SET enable_seqscan = off; SET enable_bitmapscan = off;
        SELECT b FROM io WHERE a = 7;
        COMMIT;
        SELECT heap_blks_read + heap_blks_hit > 0 AS heap, idx_blks_read + idx_blks_hit > 0 AS idx
          FROM pg_statio_user_tables WHERE relname = 'io';
        SELECT idx_blks_read IS NULL AS no_index FROM pg_statio_user_tables WHERE relname = 'io_plain';";
    let out = c.run(&["exec", path(&c.db), "-c", script]);
    code(&out, 0);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(" t    | t") && text.contains("no_index \n----------\n t"), "{text}");
}

#[test]
fn pages_of_a_temporary_table_are_local_buffers() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7 shows `Buffers: local hit=N` for a scan of a temporary table.
    let script = "CREATE TEMP TABLE tmp AS SELECT g FROM generate_series(1, 2000) g; COMMIT;
        EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT count(*) FROM tmp;";
    let out = c.run(&["exec", path(&c.db), "-c", script]);
    code(&out, 0);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Buffers: local ") && !text.contains("Buffers: shared"), "{text}");
}

#[test]
fn gather_counts_the_pages_its_workers_asked_for() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE TABLE t AS SELECT g FROM generate_series(1, 20000) g");
    let sql = "SET max_parallel_workers_per_gather = 2; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0; \
               SET min_parallel_table_scan_size = 0; EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, FORMAT JSON) SELECT count(*) FROM t";
    let rows = c.rows("main", sql);
    let explained = match &rows[0][0] {
        serde_json::Value::String(text) => serde_json::from_str(text).expect("EXPLAIN JSON"),
        other => other.clone(),
    };
    // Finalize Aggregate, Gather, Partial Aggregate, Parallel Seq Scan.
    let mut node = &explained[0]["Plan"];
    let mut hits = Vec::new();
    while node.is_object() {
        hits.push(node["Shared Hit Blocks"].as_u64().expect("Shared Hit Blocks"));
        node = &node["Plans"][0];
    }
    assert!(hits.len() == 4 && hits[3] > 0, "{explained}");
    assert!(hits.windows(2).all(|pair| pair[0] >= pair[1]), "{explained}");
}

#[test]
fn a_bad_explain_option_list_is_raised_without_the_sql_statement_line() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7: the option list is checked when a cursor runs the EXPLAIN, so the error names the
    // PL/pgSQL statement only (no `SQL statement "explain ..."` line); the body still analyzes first.
    let script = "CREATE FUNCTION ef(text) RETURNS void LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN FOR r IN EXECUTE $1 LOOP END LOOP; END $$;
        SELECT ef('explain (analyze, generic_plan) select 1');";
    let out = c.run(&["exec", path(&c.db), "-c", script]);
    code(&out, 1);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together"), "{err}");
    assert!(err.contains("PL/pgSQL function ef(text) line 1 at FOR over EXECUTE statement"), "{err}");
    assert!(!err.contains("SQL statement"), "{err}");
}

#[test]
fn verbose_explain_names_the_session_temp_schema_as_pg_temp() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7 (ruleutils `get_namespace_name_or_temp`): the own temporary schema prints as pg_temp.
    let script = "CREATE TEMP TABLE t1(f1 float8);
        CREATE FUNCTION pg_temp.mysin(float8) RETURNS float8 LANGUAGE plpgsql AS 'begin return sin($1); end';
        EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM t1 WHERE pg_temp.mysin(f1) < 0.5;";
    let out = c.run(&["exec", path(&c.db), "-c", script]);
    code(&out, 0);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("Filter: (pg_temp.mysin(t1.f1) < '0.5'::double precision)"), "{text}");
    assert!(!text.contains("pg_temp_"), "{text}");
}

#[test]
fn a_bad_explain_option_list_evaluates_nothing() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7: the option list is refused before EXECUTE arguments are evaluated or the name is looked
    // up, and a bad GENERIC_PLAN value wins over the missing parameter.
    let fail = |sql: &str| {
        let out = c.run(&["exec", path(&c.db), "-c", sql]);
        code(&out, 1);
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    code(&c.run(&["exec", path(&c.db), "-c", "CREATE SEQUENCE s"]), 0);
    let err = fail("PREPARE p AS SELECT $1; EXPLAIN (FOO) EXECUTE p(nextval('s'))");
    assert!(err.contains("unrecognized EXPLAIN option"), "{err}");
    let err = fail("EXPLAIN (FOO) EXECUTE nosuch");
    assert!(err.contains("unrecognized EXPLAIN option"), "{err}");
    let err = fail("EXPLAIN (GENERIC_PLAN 'maybe', ANALYZE) SELECT $1");
    assert!(err.contains("generic_plan requires a Boolean value"), "{err}");
    let out = c.run(&["exec", path(&c.db), "-c", "SELECT 'called=' || is_called FROM s"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("called=f"));
}

#[test]
fn equality_on_a_column_nothing_counted_takes_each_row_as_distinct() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7 (`get_variable_numdistinct`): 7 rows hold 7 values, so `<>` keeps 6 of them, and the
    // filtered side is the outer one of the join.
    let script = "EXPLAIN WITH v(x) AS (VALUES (0.0),(1),(-1),(4.2),(2),(3),(5)) SELECT * FROM v AS a, v AS b WHERE b.x != 0;";
    let out = c.run(&["exec", path(&c.db), "-c", script]);
    code(&out, 0);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (outer, inner) = (text.find("CTE Scan on v b"), text.find("CTE Scan on v a"));
    assert!(text.contains("rows=42") && outer.is_some() && outer < inner, "{text}");
}
