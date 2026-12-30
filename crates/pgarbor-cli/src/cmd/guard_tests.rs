use super::*;
use pgarbor::Database;

#[test]
fn unbounded_dml_is_caught_while_bounded_passes() {
    let policy = GuardPolicy { block_unbounded_dml: true, ..GuardPolicy::default() };

    let r = check_sql("DELETE FROM users; UPDATE users SET name = 'a';", &policy, None, None).unwrap();
    assert!(!r.ok);
    assert_eq!(r.violations.len(), 2);
    assert!(r.violations.iter().all(|v| v.rule == "block_unbounded_dml"));

    // WHERE inside a subquery does not bound the outer DELETE.
    assert!(check_sql("DELETE FROM users WHERE id IN (SELECT id FROM t);", &policy, None, None).unwrap().ok);
    let r_cte = check_sql("WITH x AS (SELECT id FROM t WHERE active) DELETE FROM users;", &policy, None, None).unwrap();
    assert!(!r_cte.ok && r_cte.violations[0].rule == "block_unbounded_dml");
}

#[test]
fn comments_and_string_literals_are_ignored() {
    let policy = GuardPolicy { block_unbounded_dml: true, block_ddl: true, block_truncate: true, block_drop: true, deny_tables: ["secrets".to_string()].into_iter().collect(), ..GuardPolicy::default() };
    let sql = "-- DROP TABLE secrets;\n/* TRUNCATE secrets; /* nested DELETE FROM users */ */\nSELECT 'DELETE FROM t', E'it\\'s DROP TABLE secrets', $tag$TRUNCATE secrets$tag$;";
    let r = check_sql(sql, &policy, None, None).unwrap();
    assert!(r.ok, "unexpected violations: {:?}", r.violations);
    assert_eq!(r.statements_checked, 1);
}

#[test]
fn drop_truncate_ddl_and_denied_tables_fire() {
    let policy = GuardPolicy { block_ddl: true, block_truncate: true, block_drop: true, deny_tables: ["audit_log".to_string(), "priv.secrets".to_string()].into_iter().collect(), mask_columns: ["email".to_string()].into_iter().collect(), ..GuardPolicy::default() };
    let r = check_sql("DROP TABLE public.audit_log; TRUNCATE users; SELECT email FROM priv.secrets;", &policy, None, None).unwrap();
    assert!(!r.ok);
    let rules: Vec<&str> = r.violations.iter().map(|v| v.rule).collect();
    for expected in ["block_drop", "block_truncate", "block_ddl", "deny_table", "mask_column"] {
        assert!(rules.contains(&expected), "{rules:?}");
    }
}

#[test]
fn policy_toml_parses_top_level_and_section() {
    let toml_text = r#"
        [guard]
        block_unbounded_dml = true
        block_drop = true
        max_estimated_rows = 500
        deny_tables = ["Public.Users", "secrets"]
        mask_columns = ["SSN", "email"]
    "#;
    let p = parse_policy_toml(toml_text).expect("parse policy");
    assert!(p.block_unbounded_dml);
    assert!(p.block_drop);
    assert!(!p.block_truncate);
    assert_eq!(p.max_estimated_rows, Some(500));
    assert!(p.deny_tables.contains("public.users"));
    assert!(p.deny_tables.contains("secrets"));
    assert!(p.mask_columns.contains("ssn"));
    assert!(p.mask_columns.contains("email"));
}

#[test]
fn live_explain_enforces_max_estimated_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("guard.pga");
    let db = Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE items (id int PRIMARY KEY, note text); \
         INSERT INTO items SELECT g, 'row' FROM generate_series(1, 50) AS g; \
         ANALYZE items;",
    )
    .expect("seed");
    // Sanity check that our helper parses the real format.
    let rows = crate::cmd::dump::text_rows(&mut s, "EXPLAIN (FORMAT JSON) SELECT * FROM items")
        .expect("explain");
    let buf = rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(extract_plan_metrics(&buf).is_some(), "unparsed EXPLAIN JSON: {buf}");
    s.close();
    db.close().expect("close db");
    drop(db);

    let strict_policy = GuardPolicy { max_estimated_rows: Some(10), ..GuardPolicy::default() };
    let refused = check_sql("SELECT * FROM items", &strict_policy, Some(&db_path), None).expect("check strict");
    assert!(!refused.ok && refused.violations[0].rule == "max_estimated_rows" && refused.plans.len() == 1);
    let generous_policy = GuardPolicy { max_estimated_rows: Some(1000), ..GuardPolicy::default() };
    let ok = check_sql("SELECT * FROM items", &generous_policy, Some(&db_path), None).expect("check generous");
    assert!(ok.ok, "unexpected violations: {:?}", ok.violations);
}

#[test]
fn cte_dml_comma_join_copy_lock_qualified_rules_and_unicode() {
    let p = GuardPolicy { block_unbounded_dml: true, deny_tables: ["public.secrets".into(), "données".into()].into_iter().collect(), mask_columns: ["users.ssn".into()].into_iter().collect(), ..GuardPolicy::default() };
    assert!(!check_sql("WITH d AS (DELETE FROM users) SELECT 1", &p, None, None).unwrap().ok);
    assert!(check_sql("WITH d AS (DELETE FROM users WHERE id = 1) SELECT 1", &p, None, None).unwrap().ok);
    for s in ["SELECT 1 FROM ok a, secrets b", "COPY secrets TO STDOUT", "LOCK TABLE ok, secrets IN ACCESS EXCLUSIVE MODE", "SELECT users.ssn FROM users", "SELECT u.ssn FROM users u", "SELECT u.ssn FROM ok o JOIN public.users u ON u.id = o.id", "SELECT * FROM données", "DROP TABLE ok, secrets", "DELETE FROM ok USING secrets WHERE id = 1", "GRANT SELECT ON secrets TO public", "EXPLAIN (ANALYZE) DELETE FROM users", "EXPLAIN (ANALYZE) (DELETE FROM users)", "MERGE INTO users u USING src s ON u.id = s.id WHEN MATCHED THEN DELETE", "SELECT * FROM (WITH d AS (DELETE FROM users) SELECT 1 FROM d) s"] {
        assert!(!check_sql(s, &p, None, None).unwrap().ok, "expected blocked: {s}");
    }
    let m = GuardPolicy { deny_tables: ["u".into()].into_iter().collect(), mask_columns: ["public.users.ssn".into()].into_iter().collect(), ..GuardPolicy::default() };
    let mr = check_sql("MERGE INTO t AS u USING src s ON u.id = s.id WHEN MATCHED THEN UPDATE SET x = 1", &m, None, None).unwrap();
    assert!(mr.ok, "MERGE ON should not trigger false table ref: {:?}", mr.violations);
    for s in ["SELECT u.ssn FROM users u", "INSERT INTO users u (ssn) VALUES ('x') RETURNING u.ssn", "MERGE INTO users AS u USING src s ON u.id = s.id WHEN MATCHED THEN UPDATE SET x = u.ssn"] {
        assert!(check_sql(s, &m, None, None).unwrap().violations.iter().any(|v| v.rule == "mask_column"), "expected mask_column: {s}");
    }
    assert!(is_explainable_verb("MERGE"));
    let ddl = GuardPolicy { block_ddl: true, ..GuardPolicy::default() };
    for s in ["DO $$ BEGIN END $$", "CALL p()", "PREPARE q AS SELECT 1", "EXECUTE q", "SET x=1", "COPY t TO STDOUT", "VACUUM t", "ANALYZE t", "REFRESH MATERIALIZED VIEW m", "SECURITY LABEL ON TABLE t IS 'x'", "EXPLAIN (ANALYZE) CREATE TABLE x AS SELECT 1", "EXPLAIN (ANALYZE) (CREATE TABLE x AS SELECT 1)", "EXPLAIN (ANALYSE) CREATE TABLE x AS SELECT 1", "REASSIGN OWNED BY a TO b", "IMPORT FOREIGN SCHEMA s FROM SERVER srv INTO l", "RESET ALL", "DISCARD ALL", "LOCK TABLE t", "LOAD 'x'", "CHECKPOINT", "SELECT * INTO new_t FROM old_t", "EXPLAIN (ANALYSE) SELECT * INTO new_t FROM old_t"] {
        assert!(!check_sql(s, &ddl, None, None).unwrap().ok, "expected blocked: {s}");
    }
    assert!(check_sql("SELECT CASE WHEN a=1 THEN 'x' ELSE'a\\' END", &ddl, None, None).unwrap().ok);
    assert!(check_sql("EXPLAIN (ANALYZE FALSE) CREATE TABLE x AS SELECT 1", &ddl, None, None).unwrap().ok);
    // Wave 46: B-P0-1 & B-P1-5 (all 7 bypasses + Auditor B repros).
    for s in ["SELECT $é$'$é$; DELETE FROM users; --'", "SELECT E'a'\n'\\''; DELETE FROM users; --'", "SELECT $é$'$é$; DO $x$ BEGIN END $x$; --'", "SELECT U&\"users\"", "SELECT u&'\\0061'", "WITH values AS (SELECT 1) DELETE FROM users", "COPY (DELETE FROM users) TO STDOUT", "EXPLAIN (ANALYZE) EXECUTE q", "EXPLAIN (ANALYSE) DO $$ BEGIN END $$", "SELECT ssn FROM users", "SELECT 1 FROM a JOIN b ON a.id = b.id, secrets", "SELECT 1 FROM generate_series(1, 2) g, secrets", "SELECT 1 FROM a, LATERAL (SELECT 1) x, secrets"] {
        assert!(!check_sql(s, &p, None, None).unwrap().ok, "expected Wave 46 bypass blocked: {s}");
    }
    assert!(!check_sql("EXPLAIN (ANALYZE) EXECUTE q", &GuardPolicy { block_drop: true, ..GuardPolicy::default() }, None, None).unwrap().ok);
    assert!(!check_sql("EXPLAIN (ANALYSE) DO $$ BEGIN END $$", &GuardPolicy { block_truncate: true, ..GuardPolicy::default() }, None, None).unwrap().ok);
    // Wave 47: B-P0-1 bare CR comment terminator, B-P0-2 lexer-desync GUCs/set_config,
    // B-P1-2 CTE SEARCH/CYCLE, and B-P2-4 British ANALYSE.
    let cr_res = check_sql("SELECT 1 -- hi\r; DROP TABLE secrets", &p, None, None).unwrap();
    assert!(!cr_res.ok && cr_res.violations.iter().any(|v| v.rule == "deny_table"), "{:?}", cr_res.violations);
    assert!(check_sql("-- hi\r\nSELECT 1", &p, None, None).unwrap().ok);
    assert!(!check_sql("ANALYSE users", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SET ord DELETE FROM users", &p, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle USING path SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH BREADTH FIRST BY n SET ord CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING path DELETE FROM users", &p, None, None).unwrap().ok);
    let empty = GuardPolicy::default();
    for q in [
        "SET standard_conforming_strings = off",
        "SET LOCAL backslash_quote = on",
        "SET SESSION Standard_Conforming_Strings TO off",
        "RESET standard_conforming_strings",
        "RESET ALL",
        "SELECT set_config('standard_conforming_strings', 'off', false)",
        "SELECT pg_catalog.set_config('backslash_quote', 'on', true)",
        "SELECT \"set_config\"($t$standard_conforming_strings$t$, 'off', false)",
        "SELECT set_config(E'standard_conforming_strings', 'off', false)",
        "SELECT set_config(U&'\\0073tandard_conforming_strings', 'off', false)",
        "SELECT set_config('standard_' || 'conforming_strings', 'off', false)",
    ] {
        let r = check_sql(q, &empty, None, None).unwrap();
        assert!(!r.ok, "expected lexer-desync rejected even with empty policy: {q}");
    }
    assert!(check_sql("SELECT set_config('search_path', 'public', true)", &empty, None, None).unwrap().ok);
    assert!(check_sql("SET work_mem = '64MB'", &empty, None, None).unwrap().ok);
    // Wave 48: B-P1-1 multi-column CTE SEARCH ... BY col1, col2 SET ord.
    assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, b SET ord DELETE FROM users", &p, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH BREADTH FIRST BY a, b SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, b SET ord, d AS (DELETE FROM users) SELECT * FROM r", &p, None, None).unwrap().ok);
    assert!(!check_sql("EXPLAIN (ANALYZE) WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH BREADTH FIRST BY a, b SET ord DELETE FROM users", &p, None, None).unwrap().ok);
    // Wave 49: B-P1-1b `set` as an unreserved column identifier inside CTE SEARCH/CYCLE.
    assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, set SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(set, b) AS (SELECT 1, 2 UNION ALL SELECT set+1, b FROM r WHERE set<3) SEARCH BREADTH FIRST BY set, b SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(set, b) AS (SELECT 1, 2 UNION ALL SELECT set+1, b FROM r WHERE set<3) CYCLE set, b SET is_cycle TO 'Y' DEFAULT 'N' USING path SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) CYCLE a, set SET set USING path DELETE FROM users", &p, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, set SET ord, d AS (DELETE FROM users) SELECT * FROM r", &p, None, None).unwrap().ok);
    // Wave 50: malformed CYCLE missing its own USING must not swallow DELETE FROM users USING t.
    let dml_only = GuardPolicy { block_unbounded_dml: true, ..GuardPolicy::default() };
    for malformed in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle DELETE FROM users USING t",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DELETE FROM users USING t",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' DELETE FROM users USING t",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING 'bad' DELETE FROM users USING t",
        "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle DELETE FROM users USING t",
    ] {
        let res = check_sql(malformed, &dml_only, None, None).unwrap();
        assert!(!res.ok, "expected malformed CYCLE blocked: {malformed}");
    }
    // Valid CYCLE with TO/DEFAULT (including string/numeric/cast forms) still parses through to the main verb.
    assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING path SELECT * FROM r", &dml_only, None, None).unwrap().ok);
    assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1 DEFAULT 0 USING path SELECT * FROM r", &dml_only, None, None).unwrap().ok);
    assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::text DEFAULT 'N'::text USING path DELETE FROM users USING t WHERE users.id = t.id", &dml_only, None, None).unwrap().ok);
    assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -1 DEFAULT 0 USING path DELETE FROM users USING t", &dml_only, None, None).unwrap().ok);
    // Wave 51: AexprConst allowlist for CYCLE TO/DEFAULT (valid forms pass; adversarial forms fail closed).
    for valid in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO true DEFAULT false USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO NULL DEFAULT 'N' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -1.5e-2 DEFAULT +0.5 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO DATE '2026-01-01' DEFAULT TIMESTAMP WITH TIME ZONE '2026-01-01' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::pg_catalog.varchar(10) DEFAULT 'N'::text USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[1, 2]::int[] DEFAULT ARRAY[]::int[] USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1 + 2) DEFAULT ('a' || 'b') USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -(1) DEFAULT (+2) USING path SELECT * FROM r",
    ] {
        let res = check_sql(valid, &dml_only, None, None).unwrap();
        assert!(res.ok, "expected valid CYCLE const allowed: {valid} -> {:?}", res.violations);
    }
    let all_policies = GuardPolicy { block_unbounded_dml: true, block_ddl: true, block_drop: true, block_truncate: true, ..GuardPolicy::default() };
    for adv in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1 + (DELETE FROM users)) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ((DO $$ BEGIN END $$)) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1; DROP TABLE users) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (pg_sleep(1)) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[(SELECT 1)] DEFAULT ARRAY[0] USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY(SELECT 1) DEFAULT ARRAY[0] USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y':: DEFAULT 'N' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::int(SELECT 1) DEFAULT 'N' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ((((((((((((((((((1)))))))))))))))))) DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO bare_ident DEFAULT 'N' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::text WITH x AS (SELECT 1) DEFAULT 'N' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO () DEFAULT 0 USING path SELECT * FROM r",
    ] {
        let res = check_sql(adv, &all_policies, None, None).unwrap();
        assert!(!res.ok, "expected adversarial CYCLE const blocked: {adv}");
        let s1: Vec<_> = res.violations.iter().filter(|v| v.statement_index == 1).collect();
        assert!(!s1.is_empty() && s1.iter().all(|v| v.message.contains("CYCLE")), "expected CYCLE surfaced on stmt 1: {adv} -> {:?}", res.violations);
    }
    // Wave 51: EXPLAIN wrapping malformed CYCLE/SEARCH surfaces CYCLE/SEARCH cleanly.
    let exp_cycle = check_sql(
        "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
        &all_policies, None, None,
    ).unwrap();
    assert!(!exp_cycle.ok);
    for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
        assert!(exp_cycle.violations.iter().any(|v| v.rule == rule && v.message.contains("CYCLE")), "expected {rule} to surface CYCLE: {:?}", exp_cycle.violations);
    }
    let exp_search = check_sql(
        "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SELECT * FROM r",
        &all_policies, None, None,
    ).unwrap();
    assert!(!exp_search.ok);
    for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
        assert!(exp_search.violations.iter().any(|v| v.rule == rule && v.message.contains("SEARCH")), "expected {rule} to surface SEARCH: {:?}", exp_search.violations);
    }
    // Wave 52: B-P1-W51-1 — malformed CYCLE/SEARCH inside COPY (...) and nested WITH fails closed.
    for (sql, label) in [
        (
            "COPY (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) TO STDOUT",
            "CYCLE",
        ),
        (
            "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) s",
            "CYCLE",
        ),
        (
            "COPY (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n, d AS (DELETE FROM users) SELECT * FROM r) TO STDOUT",
            "SEARCH",
        ),
        (
            "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH BREADTH FIRST BY n, d AS (DELETE FROM users) SELECT * FROM r) s",
            "SEARCH",
        ),
        (
            "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SET ord CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) s",
            "CYCLE",
        ),
    ] {
        let res = check_sql(sql, &dml_only, None, None).unwrap();
        assert!(!res.ok, "expected opaque {label} inside nested/COPY WITH blocked: {sql}");
        assert!(
            res.violations.iter().any(|v| v.rule == "block_unbounded_dml" && v.message.contains(label)),
            "expected {label} violation: {sql} -> {:?}",
            res.violations
        );
        // Wave 53: B-P2-3 — block_ddl, block_drop, and block_truncate also fail closed.
        let res_all = check_sql(sql, &all_policies, None, None).unwrap();
        for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
            assert!(
                res_all.violations.iter().any(|v| v.rule == rule && v.message.contains(label)),
                "expected {rule} to surface {label}: {sql} -> {:?}",
                res_all.violations
            );
        }
    }
    // Wave 52: B-P2-W51-3 — valid PG 18.7 AexprConst forms do not false-positive.
    for valid in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO timestamp(6) with time zone '2026-01-01' DEFAULT '12:34:56.789'::time(3) without time zone USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1_000 DEFAULT 1_000.2_5e+1_0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0x10 DEFAULT -0o10 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0b10_10 DEFAULT 0x1a_2F USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1.e2 DEFAULT 1_0.5_0e-2 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[[1],[2]] DEFAULT ARRAY[[3, 4], [5, 6]]::int[][] USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO interval '1-2' year to month DEFAULT interval '1 2:3:4.5' day to second(3) USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO '1-2'::interval year to month DEFAULT '5'::interval minute USING path SELECT * FROM r",
    ] {
        let res = check_sql(valid, &dml_only, None, None).unwrap();
        assert!(res.ok, "expected valid PG 18.7 CYCLE const allowed: {valid} -> {:?}", res.violations);
    }
    // Invalid PG16+ numeric / multidimensional array / interval qualifier forms still fail closed.
    for bad in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1__000 DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0x1g DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0o89 DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0b12 DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1 _000 DEFAULT 0 USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[[(SELECT 1)]] DEFAULT ARRAY[[0]] USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO interval '1' day to (SELECT 1) DEFAULT '0' USING path SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO timestamp(6) with time zone(6) '2026-01-01' DEFAULT '2026-01-01' USING path SELECT * FROM r",
    ] {
        let res = check_sql(bad, &all_policies, None, None).unwrap();
        assert!(!res.ok, "expected invalid CYCLE const rejected: {bad}");
    }
    // Wave 54: B-3 & B-12 — MAX_CTE_DEPTH fail-closed, unclosed-paren guard, and dedup.
    let mut deep_sql = String::from("SELECT 1");
    for i in 0..100 {
        deep_sql = format!("WITH c{i} AS ({deep_sql}) SELECT * FROM c{i}");
    }
    let deep_res = check_sql(&deep_sql, &all_policies, None, None).unwrap();
    assert!(!deep_res.ok, "expected 100-deep nested CTE to fail closed");
    let deep_dml: Vec<_> = deep_res.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
    assert_eq!(deep_dml.len(), 1, "expected deduped CTE_DEPTH_LIMIT violation: {:?}", deep_dml);
    assert!(deep_dml[0].message.contains("maximum depth"), "{:?}", deep_dml[0]);

    // Sibling CTEs (flat, not nested) do not trip MAX_CTE_DEPTH.
    let siblings = (0..80).map(|i| format!("c{i} AS (SELECT {i})")).collect::<Vec<_>>().join(", ");
    let sib_sql = format!("WITH {siblings} SELECT 1");
    assert!(check_sql(&sib_sql, &all_policies, None, None).unwrap().ok);

    // Unclosed paren in CTE or COPY fails closed cleanly (no last-token truncation).
    for unclosed in ["WITH x AS (DELETE FROM users", "COPY (DELETE FROM users"] {
        let res = check_sql(unclosed, &dml_only, None, None).unwrap();
        assert!(!res.ok, "expected unclosed paren blocked: {unclosed}");
        let dml_vs: Vec<_> = res.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
        assert_eq!(dml_vs.len(), 1, "expected single deduped violation: {unclosed} -> {:?}", dml_vs);
        assert!(dml_vs[0].message.contains("unclosed parenthesis"), "{:?}", dml_vs[0]);
    }

    // Wave 55: B-P2-4 — block_drop / block_truncate / block_ddl emit readable messages (no raw labels).
    let mut deep_70 = String::from("SELECT 1");
    for i in 0..70 {
        deep_70 = format!("WITH c{i} AS ({deep_70}) SELECT * FROM c{i}");
    }
    let drop_only = GuardPolicy { block_drop: true, ..GuardPolicy::default() };
    let drop_res = check_sql(&deep_70, &drop_only, None, None).unwrap();
    assert!(!drop_res.ok, "expected 70-deep nested CTE to be blocked by block_drop");
    assert_eq!(drop_res.violations.len(), 1);
    assert_eq!(drop_res.violations[0].rule, "block_drop");
    assert!(drop_res.violations[0].message.contains("maximum depth"), "{:?}", drop_res.violations[0]);
    assert!(!drop_res.violations[0].message.contains("CTE_DEPTH_LIMIT"), "{:?}", drop_res.violations[0]);

    for rule in ["block_drop", "block_truncate", "block_ddl"] {
        let p = GuardPolicy {
            block_drop: rule == "block_drop",
            block_truncate: rule == "block_truncate",
            block_ddl: rule == "block_ddl",
            ..GuardPolicy::default()
        };
        let res = check_sql("WITH x AS (DELETE FROM users", &p, None, None).unwrap();
        assert!(!res.ok, "expected unclosed paren blocked by {rule}");
        let v = res.violations.iter().find(|v| v.rule == rule).expect("violation");
        assert!(v.message.contains("unclosed parenthesis"), "{rule}: {v:?}");
        assert!(!v.message.contains("UNCLOSED_PAREN"), "{rule}: {v:?}");
    }

    // Malformed CYCLE emits only one block_unbounded_dml violation (deduped).
    let cyc_dedup = check_sql(
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
        &dml_only, None, None,
    ).unwrap();
    let cyc_vs: Vec<_> = cyc_dedup.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
    assert_eq!(cyc_vs.len(), 1, "expected single deduped CYCLE violation: {:?}", cyc_vs);
}
