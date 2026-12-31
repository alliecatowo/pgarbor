use super::*;

#[test]
fn do_block_session_authorization_lifecycle() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE ROLE u1 LOGIN; CREATE ROLE u2 LOGIN;")?;

    // SET SESSION AUTHORIZATION persists across DO completion and clears role + is_superuser.
    s.simple_query("SET ROLE u2;")?;
    s.simple_query("DO $$ BEGIN SET SESSION AUTHORIZATION u1; END $$;")?;
    assert_eq!(identity_pair(&mut s)?, ("u1".into(), "u1".into()));
    assert_eq!(scalar_text(&mut s, "SHOW role")?, "none");
    assert_eq!(scalar_text(&mut s, "SHOW is_superuser")?, "off");

    // Superuser authenticated session can still switch after SET SESSION AUTHORIZATION u1,
    // and SET LOCAL SESSION AUTHORIZATION reverts at statement commit.
    s.simple_query(
        "DO $$ \
         DECLARE su text; cu text; \
         BEGIN \
             SET LOCAL SESSION AUTHORIZATION u2; \
             SELECT session_user, current_user INTO su, cu; \
             IF su <> 'u2' OR cu <> 'u2' THEN RAISE EXCEPTION 'local failed: %, %', su, cu; END IF; \
         END $$;",
    )?;
    assert_eq!(identity_pair(&mut s)?, ("u1".into(), "u1".into()));

    // Nested subtransaction rollback restores session_user and current_user (assert switch before raise).
    s.simple_query(
        "DO $$ \
         DECLARE su text; cu text; \
         BEGIN \
             BEGIN \
                 SET SESSION AUTHORIZATION u2; \
                 SELECT session_user, current_user INTO su, cu; \
                 IF su <> 'u2' OR cu <> 'u2' THEN RAISE EXCEPTION 'inner switch failed: %, %', su, cu; END IF; \
                 RAISE EXCEPTION 'rollback auth'; \
             EXCEPTION WHEN others THEN \
                 IF SQLERRM <> 'rollback auth' THEN RAISE; END IF; \
             END; \
         END $$;",
    )?;
    assert_eq!(identity_pair(&mut s)?, ("u1".into(), "u1".into()));

    // set_config('session_authorization', ...) and RESET SESSION AUTHORIZATION.
    s.simple_query("SELECT set_config('session_authorization', 'u2', false);")?;
    assert_eq!(identity_pair(&mut s)?, ("u2".into(), "u2".into()));
    s.simple_query("DO $$ BEGIN RESET SESSION AUTHORIZATION; END $$;")?;
    assert_eq!(identity_pair(&mut s)?, ("postgres".into(), "postgres".into()));
    assert_eq!(scalar_text(&mut s, "SHOW is_superuser")?, "on");

    // SECURITY DEFINER function rejects SET/RESET/set_config('session_authorization') with 42501.
    s.simple_query(
        "CREATE FUNCTION f_secdef_auth() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN SET SESSION AUTHORIZATION u1; END $$; \
         CREATE FUNCTION f_secdef_reset() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN RESET SESSION AUTHORIZATION; END $$; \
         CREATE FUNCTION f_secdef_cfg() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN PERFORM set_config('session_authorization', 'u1', false); END $$;",
    )?;
    for sql in ["SELECT f_secdef_auth()", "SELECT f_secdef_reset()", "SELECT f_secdef_cfg()"] {
        let err = s.simple_query(sql).expect_err("SECURITY DEFINER must reject 42501");
        assert_eq!(err.sqlstate.code(), "42501", "{sql}");
    }

    // Non-superuser login denied 42501 for another role, allowed for self and RESET.
    let mut u1 = db.session("main", SessionOptions { user: "u1".into(), ..SessionOptions::default() })?;
    let err = u1
        .simple_query("DO $$ BEGIN SET SESSION AUTHORIZATION u2; END $$;")
        .expect_err("non-superuser must be denied 42501");
    assert_eq!(err.sqlstate.code(), "42501");
    u1.simple_query("DO $$ BEGIN SET SESSION AUTHORIZATION u1; RESET SESSION AUTHORIZATION; END $$;")?;
    assert_eq!(identity_pair(&mut u1)?, ("u1".into(), "u1".into()));
    Ok(())
}

#[test]
fn do_block_session_authorization_syncs_library_guc_rights() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE ROLE u1 LOGIN;")?;

    // Downgrade via DO block must also clear GucInner::rights.superuser for library GUCs.
    s.simple_query("DO $$ BEGIN SET SESSION AUTHORIZATION u1; END $$;")?;
    assert_eq!(identity_pair(&mut s)?, ("u1".into(), "u1".into()));
    let err = s
        .simple_query("SET pgcrypto.builtin_crypto_enabled = 'fips';")
        .expect_err("non-superuser u1 must be denied library superuser GUC");
    assert_eq!(err.sqlstate.code(), "42501");

    // Reset back to superuser and verify library GUC succeeds again.
    s.simple_query("DO $$ BEGIN RESET SESSION AUTHORIZATION; END $$;")?;
    s.simple_query("SET pgcrypto.builtin_crypto_enabled = 'on';")?;

    // Mirror rollback case: downgrade inside txn, trigger rights check as u1, then ROLLBACK.
    s.simple_query("BEGIN; DO $$ BEGIN SET SESSION AUTHORIZATION u1; END $$; SET work_mem = '8MB';")?;
    let err = s
        .simple_query("SET pgcrypto.builtin_crypto_enabled = 'fips';")
        .expect_err("u1 inside txn must be denied library superuser GUC");
    assert_eq!(err.sqlstate.code(), "42501");
    s.simple_query("ROLLBACK;")?;
    assert_eq!(identity_pair(&mut s)?, ("postgres".into(), "postgres".into()));
    s.simple_query("SET pgcrypto.builtin_crypto_enabled = 'on';")?;
    Ok(())
}

#[test]
fn parallel_worker_pg_settings_preserves_raw_units() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE TABLE t_p(id int); \
         INSERT INTO t_p SELECT g FROM generate_series(1, 10) g; \
         CREATE FUNCTION f_worker_setting(p text) RETURNS text LANGUAGE sql PARALLEL SAFE AS $$ \
             SELECT setting FROM pg_settings WHERE name = p \
         $$; \
         SET debug_parallel_query = 'on'; \
         SET max_parallel_workers_per_gather = 2; \
         SET parallel_setup_cost = 0; \
         SET parallel_tuple_cost = 0; \
         SET work_mem = '4MB';",
    )?;
    let explain = s.simple_query(
        "EXPLAIN SELECT f_worker_setting('work_mem') FROM t_p",
    )?;
    let plan_text = match explain.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .filter_map(|r| match r.first() {
                Some(Datum::Text(t)) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => panic!("expected EXPLAIN rows"),
    };
    assert!(plan_text.contains("Gather"), "expected Gather in plan:\n{plan_text}");
    assert_eq!(scalar_text(&mut s, "SELECT f_worker_setting('work_mem') FROM t_p")?, "4096");
    assert_eq!(
        scalar_text(&mut s, "SELECT f_worker_setting('max_parallel_workers_per_gather') FROM t_p")?,
        "0"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT f_worker_setting('debug_parallel_query') FROM t_p")?,
        "off"
    );
    Ok(())
}

#[test]
fn do_block_load_library_checks_superuser_and_security_definer() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE ROLE u_loader LOGIN; \
         CREATE FUNCTION f_load_auto_explain() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN LOAD 'auto_explain'; END $$;",
    )?;
    // Superuser succeeds and actually loads `auto_explain`.
    s.simple_query("DO $$ BEGIN LOAD 'auto_explain'; END $$;")?;
    assert!(scalar_text(&mut s, "SHOW auto_explain.log_min_duration")?.len() > 0);

    // Non-superuser fails 42501 directly, succeeds via SECURITY DEFINER owned by superuser.
    let mut u = db.session("main", SessionOptions { user: "u_loader".into(), ..SessionOptions::default() })?;
    let err = u.simple_query("DO $$ BEGIN LOAD 'auto_explain'; END $$;").expect_err("non-superuser LOAD must fail");
    assert_eq!(err.sqlstate.code(), "42501");
    u.simple_query("SELECT f_load_auto_explain()")?;
    Ok(())
}

#[test]
fn do_block_explain_create_table_as_execute() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "PREPARE p_ctas(int) AS SELECT $1 + 1 AS v; \
         CREATE TABLE exp_log (kind text, line text);",
    )?;
    s.simple_query(
        "DO $$ \
         DECLARE r record; \
         BEGIN \
             FOR r IN EXECUTE 'EXPLAIN (COSTS OFF) CREATE TEMP TABLE t_exp AS EXECUTE p_ctas(41)' LOOP \
                 INSERT INTO exp_log VALUES ('plain', r.\"QUERY PLAN\"); \
             END LOOP; \
             FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) CREATE TEMP TABLE t_exp AS EXECUTE p_ctas(41)' LOOP \
                 INSERT INTO exp_log VALUES ('analyze', r.\"QUERY PLAN\"); \
             END LOOP; \
             FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) CREATE TEMP TABLE t_exp_nd AS EXECUTE p_ctas(41) WITH NO DATA' LOOP \
                 INSERT INTO exp_log VALUES ('nodata', r.\"QUERY PLAN\"); \
             END LOOP; \
             FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) CREATE TEMP TABLE IF NOT EXISTS t_exp AS EXECUTE p_ctas(99)' LOOP \
                 INSERT INTO exp_log VALUES ('skip', r.\"QUERY PLAN\"); \
             END LOOP; \
             FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) CREATE TEMP TABLE IF NOT EXISTS t_exp AS EXECUTE no_such_prep(1)' LOOP \
                 INSERT INTO exp_log VALUES ('skip_missing', r.\"QUERY PLAN\"); \
             END LOOP; \
         END $$;",
    )?;
    assert!(scalar_text(&mut s, "SELECT string_agg(line, E'\\n') FROM exp_log WHERE kind = 'plain'")?.contains("Result"));
    let analyze_text = scalar_text(&mut s, "SELECT string_agg(line, E'\\n') FROM exp_log WHERE kind = 'analyze'")?;
    assert!(analyze_text.contains("Result") && analyze_text.contains("actual rows="), "unexpected ANALYZE plan:\n{analyze_text}");
    assert!(scalar_text(&mut s, "SELECT string_agg(line, E'\\n') FROM exp_log WHERE kind = 'nodata'")?.contains("never executed"));
    assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM exp_log WHERE kind IN ('skip', 'skip_missing')")?, "0");
    assert_eq!(scalar_text(&mut s, "SELECT v::text FROM t_exp")?, "42");
    assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM t_exp_nd")?, "0");
    Ok(())
}

#[test]
fn system_catalog_index_stats_import() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let before_parent = scalar_text(
        &mut s,
        "SELECT relpages::text || '|' || reltuples::int4::text || '|' || relallvisible::text FROM pg_class WHERE relname = 'pg_class'",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pg_restore_relation_stats('version', 180000, 'schemaname', 'pg_catalog', 'relname', 'pg_class_oid_index', 'relpages', 77, 'reltuples', 123.0::float4)::text",
        )?,
        "true"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT relpages::text FROM pg_class WHERE relname = 'pg_class_oid_index'")?,
        "77"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT reltuples::int4::text FROM pg_class WHERE relname = 'pg_class_oid_index'")?,
        "123"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT relpages::text || '|' || reltuples::int4::text || '|' || relallvisible::text FROM pg_class WHERE relname = 'pg_class'",
        )?,
        before_parent,
        "restoring system index stats must not clobber owning system table stats"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pg_restore_attribute_stats('version', 180000, 'schemaname', 'pg_catalog', 'relname', 'pg_class_oid_index', 'attnum', 1::int2, 'inherited', false, 'null_frac', 0.0::float4, 'avg_width', 4, 'n_distinct', (-1.0)::float4)::text",
        )?,
        "true"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT schemaname || '|' || tablename || '|' || attname FROM pg_stats WHERE tablename = 'pg_class_oid_index'",
        )?,
        "pg_catalog|pg_class_oid_index|oid"
    );
    let err = s
        .simple_query("SELECT pg_restore_relation_stats('version', 180000, 'schemaname', 'pg_catalog', 'relname', 'pg_database_oid_index', 'relpages', 5)")
        .expect_err("shared catalog index must be rejected");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "cannot modify statistics for shared relation");
    Ok(())
}

#[test]
fn wave62_closures_and_file_fdw_plan_defaults() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // TYP-42: currtid2 returns live tid, and honestly rejects moved/non-live tids (no successor chain).
    s.simple_query("CREATE TABLE w62_ct(id int); INSERT INTO w62_ct VALUES (1); UPDATE w62_ct SET id = 2;")?;
    assert_eq!(scalar_text(&mut s, "SELECT currtid2('w62_ct', '(0,2)')::text")?, "(0,2)");
    let err = s
        .simple_query("SELECT currtid2('w62_ct', '(0,1)')")
        .expect_err("non-live updated tid must fail 0A000");
    assert_eq!(err.sqlstate.code(), "0A000");

    // SQL-10: FORMAT JSON ENCODING UTF16/UTF32 binds, deparses, returns NULL for NULL bytea, and raises 22023 on non-NULL.
    assert_eq!(
        scalar_text(&mut s, "SELECT coalesce(JSON(NULL::bytea FORMAT JSON ENCODING UTF16)::text, 'NULL')")?,
        "NULL"
    );
    s.simple_query("CREATE VIEW w62_u16 AS SELECT JSON(NULL::bytea FORMAT JSON ENCODING UTF16) AS a;")?;
    assert!(
        scalar_text(&mut s, "SELECT pg_get_viewdef('w62_u16')")?.contains("FORMAT JSON ENCODING UTF16"),
        "viewdef must preserve UTF16 encoding"
    );
    for (enc, name) in [("UTF16", "UTF16"), ("UTF32", "UTF32")] {
        let err = s
            .simple_query(&format!("SELECT JSON(E'\\\\x31'::bytea FORMAT JSON ENCODING {enc})"))
            .expect_err("unsupported JSON source encoding must fail 22023");
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, format!("invalid source encoding name \"{name}\""));
    }

    // SQL-04: ON CONFLICT DO NOTHING on view invokes INSTEAD OF INSERT; arbiter raises 42P10.
    s.simple_query(
        "CREATE TABLE w62_bt(a int); \
         CREATE VIEW w62_bv AS SELECT a FROM w62_bt; \
         CREATE FUNCTION w62_io() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN INSERT INTO w62_bt VALUES (NEW.a); RETURN NEW; END $$; \
         CREATE TRIGGER w62_tr INSTEAD OF INSERT ON w62_bv FOR EACH ROW EXECUTE FUNCTION w62_io(); \
         INSERT INTO w62_bv VALUES (7) ON CONFLICT DO NOTHING;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT a::text FROM w62_bt")?, "7");
    let err = s
        .simple_query("INSERT INTO w62_bv VALUES (8) ON CONFLICT (a) DO NOTHING")
        .expect_err("view arbiter must fail 42P10");
    assert_eq!(err.sqlstate.code(), "42P10");

    // SQL-01: modifying CTE (DELETE, INSERT, UPDATE) in DECLARE CURSOR emits exact PG 18.7 0A000 message.
    for dml in [
        "DELETE FROM w62_bt RETURNING *",
        "INSERT INTO w62_bt VALUES (9) RETURNING *",
        "UPDATE w62_bt SET a = 10 RETURNING *",
    ] {
        let err = s
            .simple_query(&format!("BEGIN; DECLARE c_w62 CURSOR FOR WITH d AS ({dml}) SELECT * FROM d;"))
            .expect_err("modifying cursor must fail 0A000");
        assert_eq!(err.sqlstate.code(), "0A000");
        assert_eq!(err.message, "DECLARE CURSOR must not contain data-modifying statements in WITH");
        s.simple_query("ROLLBACK;")?;
    }

    // CAT-48: pg_get_wal_summarizer_state() with summarize_wal = off.
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT summarized_tli::text || '|' || summarized_lsn::text || '|' || pending_lsn::text || '|' || coalesce(summarizer_pid::text, 'NULL') FROM pg_get_wal_summarizer_state()",
        )?,
        "0|0/0|0/0|NULL"
    );

    // file_fdw DEFAULT + C-P2-1 constant-folding error on empty CSV and missing file (B-P2-1).
    let dir = tempfile::tempdir().expect("tempdir");
    let csv = dir.path().join("def.csv");
    let empty = dir.path().join("empty.csv");
    let missing = dir.path().join("missing.csv");
    let csv_sql = csv.display().to_string().replace('\'', "''");
    let empty_sql = empty.display().to_string().replace('\'', "''");
    let missing_sql = missing.display().to_string().replace('\'', "''");
    std::fs::write(&csv, "1,\\D\n2,custom\n").expect("write csv");
    std::fs::write(&empty, "").expect("write empty");
    s.simple_query(&format!(
        "CREATE EXTENSION file_fdw; \
         CREATE SERVER w62_fs FOREIGN DATA WRAPPER file_fdw; \
         CREATE FOREIGN TABLE w62_ft(id int, label text DEFAULT 'fallback') SERVER w62_fs \
             OPTIONS (format 'csv', filename '{csv_sql}', default '\\D'); \
         CREATE FOREIGN TABLE w62_ft_bad(id int, bad int DEFAULT (1/0)) SERVER w62_fs \
             OPTIONS (format 'csv', filename '{empty_sql}', default '\\D'); \
         CREATE FOREIGN TABLE w62_ft_missing(id int, bad int DEFAULT (1/0)) SERVER w62_fs \
             OPTIONS (format 'csv', filename '{missing_sql}', default '\\D');"
    ))?;
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(id::text || ':' || label, ',' ORDER BY id) FROM w62_ft")?,
        "1:fallback,2:custom"
    );
    let err = s.simple_query("SELECT * FROM w62_ft_bad").expect_err("empty CSV must still fold DEFAULT (1/0)");
    assert_eq!(err.sqlstate.code(), "22012");
    let err = s.simple_query("SELECT * FROM w62_ft_missing").expect_err("missing CSV must still fold DEFAULT (1/0) before open");
    assert_eq!(err.sqlstate.code(), "22012");
    Ok(())
}

#[test]
fn gh_481_short_neighbor_keys_do_not_exhaust_rowid_space() -> Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("gh481.pga");

    {
        let db = Database::create(&path, crate::types::OpenOptions::default())?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query(
            "CREATE TABLE t_brin_481(x int); \
             CREATE INDEX ON t_brin_481 USING brin (x); \
             INSERT INTO t_brin_481 VALUES (1), (2);",
        )?;
        assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM t_brin_481")?, "2");

        s.simple_query(
            "CREATE TABLE t_nnd_481(x int); \
             CREATE UNIQUE INDEX ON t_nnd_481 (x NULLS FIRST) NULLS NOT DISTINCT; \
             INSERT INTO t_nnd_481 VALUES (NULL);",
        )?;
        assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM t_nnd_481")?, "1");
    }

    // Reopen cold so max_rowid() initializes rowid counters against adjacent short index keys.
    {
        let db = Database::open(&path, crate::types::OpenOptions::default())?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("INSERT INTO t_brin_481 VALUES (3);")?;
        assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM t_brin_481")?, "3");

        s.simple_query("INSERT INTO t_nnd_481 VALUES (1);")?;
        assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM t_nnd_481")?, "2");
    }
    Ok(())
}
