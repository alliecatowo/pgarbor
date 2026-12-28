use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn extended_statistics_require_the_privileges_of_the_table_owner() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE samples (a int, b int)");
    execute(&mut s, "INSERT INTO samples VALUES (1, 1), (2, 2), (3, 3)");
    execute(&mut s, "CREATE STATISTICS samples_cols ON a, b FROM samples");
    execute(&mut s, "CREATE STATISTICS samples_expr ON (a + 1) FROM samples");
    execute(&mut s, "ANALYZE samples");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "GRANT SELECT ON samples TO reader");
    let count = "SELECT count(*) FROM pg_stats_ext WHERE tablename = 'samples'";
    let expr_count = "SELECT count(*) FROM pg_stats_ext_exprs WHERE tablename = 'samples'";
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(2)]]);
    assert_eq!(rows(&mut s, expr_count), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "SET ROLE reader");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, expr_count), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn vacuum_and_analyze_schedule_ordinary_inheritance_children() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE p(a int)");
    execute(&mut s, "CREATE TABLE c() INHERITS (p)");
    execute(&mut s, "INSERT INTO c VALUES (1), (2)");
    execute(&mut s, "VACUUM p");
    assert_eq!(rows(&mut s, "SELECT reltuples FROM pg_class WHERE relname = 'c'"), vec![vec![Datum::Float4(2.0)]]);
    execute(&mut s, "ANALYZE p");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats WHERE tablename = 'c'"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats WHERE tablename = 'p' AND inherited"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn vacuum_does_not_reevaluate_expression_indexes() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(&mut s, "CREATE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i'");
    execute(&mut s, "CREATE INDEX idx ON t(f(a)) WHERE f(a) > 0");
    execute(&mut s, "CREATE OR REPLACE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i / (i - i)'");
    execute(&mut s, "VACUUM t");
    assert_eq!(rows(&mut s, "SELECT reltuples FROM pg_class WHERE relname = 'idx'"), vec![vec![Datum::Float4(2.0)]]);
    assert_eq!(s.simple_query("ANALYZE t").unwrap_err().sqlstate.code(), "22012");
}

#[test]
fn index_expression_statistics_use_the_default_target() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE target (a int)");
    execute(&mut s, "INSERT INTO target VALUES (0), (1), (0), (1), (0), (1), (0), (1)");
    execute(&mut s, "CREATE INDEX target_expr ON target((a + 1))");
    execute(&mut s, "SET default_statistics_target = 1");
    execute(&mut s, "ANALYZE target");
    let sql = "SELECT most_common_vals::text FROM pg_stats WHERE tablename = 'target_expr'";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("{1}")]]);
}

#[test]
fn forced_row_security_hides_statistics_even_from_owner() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE guarded(a int)");
    execute(&mut s, "INSERT INTO guarded VALUES (1),(2),(3)");
    execute(&mut s, "CREATE STATISTICS guarded_expr ON (a + 1) FROM guarded");
    execute(&mut s, "ANALYZE guarded");
    execute(&mut s, "CREATE ROLE owner");
    execute(&mut s, "ALTER TABLE guarded OWNER TO owner");
    execute(&mut s, "ALTER TABLE guarded ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "ALTER TABLE guarded FORCE ROW LEVEL SECURITY");
    execute(&mut s, "SET ROLE owner");
    for view in ["pg_stats", "pg_stats_ext", "pg_stats_ext_exprs"] {
        let sql = format!("SELECT count(*) FROM {view} WHERE tablename = 'guarded'");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(0)]]);
    }
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "ALTER ROLE owner BYPASSRLS");
    execute(&mut s, "SET ROLE owner");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats WHERE tablename = 'guarded'"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn statistics_expressions_follow_column_renames() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE STATISTICS ex ON (a + 1) FROM t");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_stats_ext_exprs WHERE tablename = 't' AND avg_width IS NULL"), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "ALTER TABLE t RENAME COLUMN a TO b");
    assert_eq!(rows(&mut s, "SELECT pg_get_statisticsobjdef(oid) FROM pg_statistic_ext WHERE stxname = 'ex'"), vec![vec![Datum::text("CREATE STATISTICS public.ex ON (b + 1) FROM t")]]);
    execute(&mut s, "INSERT INTO t VALUES (1),(2),(3)");
    execute(&mut s, "ANALYZE t");
    assert_eq!(rows(&mut s, "SELECT avg_width FROM pg_stats_ext_exprs WHERE statistics_name = 'ex'"), vec![vec![Datum::Int4(4)]]);
}

#[test]
fn disabled_statistics_objects_do_not_change_enabled_object_target() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1),(2),(3)");
    execute(&mut s, "CREATE STATISTICS off_expr ON (a + 1) FROM t");
    execute(&mut s, "CREATE STATISTICS on_expr ON (a + 2) FROM t");
    execute(&mut s, "ALTER STATISTICS off_expr SET STATISTICS 0");
    execute(&mut s, "ANALYZE t");
    let sql = "SELECT avg_width FROM pg_stats_ext_exprs WHERE tablename = 't' ORDER BY statistics_name";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null], vec![Datum::Int4(4)]]);
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a SET STATISTICS 0");
    execute(&mut s, "DROP STATISTICS on_expr");
    execute(&mut s, "CREATE STATISTICS on_expr ON (a + 2) FROM t");
    execute(&mut s, "ANALYZE t");
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null], vec![Datum::Null]]);
}

#[test]
fn inherited_analyze_locks_the_child_before_reading_rows() {
    let (db, mut owner) = crate::support::open_main();
    let mut analyzer = session(&db, "main");
    execute(&mut owner, "CREATE TABLE p(a int)");
    execute(&mut owner, "CREATE TABLE c() INHERITS (p)");
    execute(&mut owner, "INSERT INTO c VALUES (1),(2)");
    execute(&mut owner, "BEGIN");
    execute(&mut owner, "LOCK TABLE c IN ACCESS EXCLUSIVE MODE");
    execute(&mut analyzer, "SET lock_timeout = '10ms'");
    assert_eq!(analyzer.simple_query("ANALYZE ONLY p").expect_err("child locked").sqlstate.code(), "55P03");
    execute(&mut owner, "ROLLBACK");
    execute(&mut analyzer, "ANALYZE ONLY p");
}

#[test]
fn maintenance_keeps_the_page_estimate_for_brin_indexes() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t SELECT i FROM generate_series(1,1000) i");
    execute(&mut s, "CREATE INDEX t_brin ON t USING brin(a)");
    let sql = "SELECT relpages FROM pg_class WHERE relname = 't_brin'";
    let before = rows(&mut s, sql);
    execute(&mut s, "ANALYZE t");
    assert_eq!(rows(&mut s, sql), before);
    execute(&mut s, "VACUUM t");
    assert_eq!(rows(&mut s, sql), before);
}

#[test]
fn skip_locked_drops_the_partitions_of_a_parent_it_cannot_look_at() {
    let (db, mut owner) = crate::support::open_main();
    let mut maintainer = session(&db, "main");
    execute(&mut owner, "CREATE TABLE pp(a int) PARTITION BY RANGE (a)");
    execute(&mut owner, "CREATE TABLE leaf PARTITION OF pp FOR VALUES FROM (0) TO (100)");
    execute(&mut owner, "INSERT INTO pp VALUES (1)");
    let tuples = "SELECT reltuples FROM pg_class WHERE relname = 'leaf'";
    let skipped = |s: &mut pgarbor::Session, sql: &str, verb: &str| {
        let output = s.simple_query(sql).unwrap();
        let messages: Vec<&str> = output[0].notices.iter().map(|n| n.message.as_str()).collect();
        assert_eq!(messages, [format!("skipping {verb} of \"pp\" --- lock not available")], "{sql}");
    };

    execute(&mut owner, "BEGIN; LOCK TABLE ONLY pp IN ACCESS EXCLUSIVE MODE");
    skipped(&mut maintainer, "VACUUM (SKIP_LOCKED) pp", "vacuum");
    skipped(&mut maintainer, "ANALYZE (SKIP_LOCKED) pp", "analyze");
    assert_eq!(rows(&mut maintainer, tuples), vec![vec![Datum::Float4(-1.0)]]);
    // A partition named on its own is still processed.
    skipped(&mut maintainer, "VACUUM (SKIP_LOCKED) pp, leaf", "vacuum");
    assert_eq!(rows(&mut maintainer, tuples), vec![vec![Datum::Float4(1.0)]]);
    execute(&mut owner, "ROLLBACK");

    // SHARE only blocks the work on the parent: its partitions were already listed.
    execute(&mut owner, "INSERT INTO pp VALUES (2)");
    execute(&mut owner, "BEGIN; LOCK TABLE ONLY pp IN SHARE MODE");
    skipped(&mut maintainer, "VACUUM (SKIP_LOCKED) pp", "vacuum");
    assert_eq!(rows(&mut maintainer, tuples), vec![vec![Datum::Float4(2.0)]]);
}

#[test]
fn column_type_changes_rebind_extended_statistics() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "CREATE STATISTICS mods ON (a % 2) FROM t");
    execute(&mut s, "CREATE STATISTICS cols ON a, b FROM t");
    let error = s.simple_query("ALTER TABLE t ALTER a TYPE text USING a::text").unwrap_err();
    assert_eq!(error.sqlstate.code(), "42883");
    assert_eq!(error.message, "operator does not exist: text % integer");
    let error = s.simple_query("ALTER TABLE t ALTER b TYPE xml USING NULL").unwrap_err();
    assert_eq!(error.sqlstate.code(), "0A000");
    assert_eq!(
        error.message,
        "column \"b\" cannot be used in statistics because its type xml has no default btree operator class"
    );
    execute(&mut s, "ALTER TABLE t ALTER a TYPE bigint");
    execute(&mut s, "INSERT INTO t VALUES (3000000000, 1), (3000000001, 2)");
    execute(&mut s, "ANALYZE t");
}

#[test]
fn analyze_evaluates_stored_expressions_as_the_table_owner() {
    let (_db, mut s) = crate::support::open_main();
    for sql in [
        "CREATE ROLE owner",
        "CREATE ROLE maintainer",
        "GRANT CREATE ON SCHEMA public TO owner",
        "SET ROLE owner",
        "CREATE TABLE secret (x int)",
        "INSERT INTO secret VALUES (1)",
        "CREATE TABLE t (a int)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE FUNCTION f(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS \
         'BEGIN RETURN i + (SELECT x FROM public.secret); END'",
        "CREATE INDEX ON t (f(a)) WHERE f(a) > 0",
        "CREATE STATISTICS st ON (f(a)) FROM t",
        "GRANT MAINTAIN ON t TO maintainer",
        "SET ROLE maintainer",
        "ANALYZE t",
        "VACUUM (ANALYZE) t",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT current_user::text"), vec![vec![Datum::Text("maintainer".into())]]);
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "CREATE OR REPLACE FUNCTION f(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN i / 0; END'");
    execute(&mut s, "SET ROLE maintainer");
    assert_eq!(s.simple_query("ANALYZE t").unwrap_err().sqlstate.code(), "22012");
    assert_eq!(rows(&mut s, "SELECT current_user::text"), vec![vec![Datum::Text("maintainer".into())]]);
}

#[test]
fn analyze_measures_range_multirange_and_inet_columns() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE r(v int4range, n numrange, t tsrange, i8 int8range, m int4multirange, \
                     nm nummultirange, mm int8multirange, a inet)");
    execute(&mut s, "INSERT INTO r VALUES \
        ('[1,5)', '[1.5,2.25]', '[\"2020-01-01\",)', '[1,2)', '{[1,5),[7,9)}', '{[1,2],[3.5,4]}', '{}', '1.2.3.4'), \
        ('empty', '(,)', 'empty', '(,5)', '{}', '{(,1),[2,)}', '{(,)}', '::1'), \
        ('(,3)', '(1,]', '(,\"2020-01-01\"]', '[1,)', '{[1,2)}', '{(,)}', '{[1,2),[4,6),[8,9)}', '10.0.0.0/8')");
    execute(&mut s, "ANALYZE r");
    // `pg_stats.avg_width` on PostgreSQL 18.6.
    let want = [("a", 11), ("i8", 16), ("m", 21), ("mm", 31), ("n", 12), ("nm", 29), ("t", 11), ("v", 10)];
    let want: Vec<_> = want.into_iter().map(|(name, width)| vec![Datum::Text(name.into()), Datum::Int4(width)]).collect();
    assert_eq!(rows(&mut s, "SELECT attname::text, avg_width FROM pg_stats WHERE tablename = 'r' ORDER BY 1"), want);
}

#[test]
fn analyze_evaluates_partial_index_predicates_without_expression_statistics() {
    let (_db, mut s) = crate::support::open_main();
    for sql in [
        "CREATE TABLE t(a int, b int[])",
        "CREATE INDEX br ON t USING brin(a) WHERE a > 5",
        "CREATE INDEX gi ON t USING gin(b) WHERE a > 5",
        "CREATE INDEX bt ON t (a) WHERE a > 5",
    ] {
        execute(&mut s, sql);
    }
    // PostgreSQL 18.6 `pg_class.reltuples`.
    let mut check = |changes: &[&str], names: &[&str], tuples: f32| {
        for sql in changes {
            execute(&mut s, sql);
        }
        let want: Vec<_> = names.iter().map(|n| vec![Datum::Text((*n).into()), Datum::Float4(tuples)]).collect();
        let got = "SELECT relname::text, reltuples FROM pg_class WHERE relname IN ('br', 'bt', 'ex', 'gi') ORDER BY 1";
        assert_eq!(rows(&mut s, got), want, "{changes:?}");
    };
    let plain = ["br", "bt", "gi"];
    check(&["INSERT INTO t SELECT g, ARRAY[g] FROM generate_series(1,20) g", "ANALYZE t"], &plain, 15.0);
    check(&["INSERT INTO t SELECT g, ARRAY[g] FROM generate_series(21,30) g", "ANALYZE t(b)"], &plain, 25.0);
    check(&[
        "ALTER TABLE t ALTER a SET STATISTICS 0",
        "ALTER TABLE t ALTER b SET STATISTICS 0",
        "INSERT INTO t SELECT g, ARRAY[g] FROM generate_series(31,40) g",
        "ANALYZE t",
    ], &plain, 35.0);
    check(&["DELETE FROM t", "ANALYZE t"], &plain, 0.0);
    // A column list leaves index expressions unevaluated, but not the predicate.
    check(&[
        "CREATE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i'",
        "CREATE INDEX ex ON t USING brin((f(a))) WHERE a > 5",
        "INSERT INTO t SELECT g, ARRAY[g] FROM generate_series(1,10) g",
        "CREATE OR REPLACE FUNCTION f(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN i / 0; END'",
        "ANALYZE t(a)",
    ], &["br", "bt", "ex", "gi"], 5.0);
}

#[test]
fn skipped_analyze_keeps_no_lock_of_its_own() {
    let (db, mut holder) = crate::support::open_main();
    let mut s = session(&db, "main");
    execute(&mut holder, "CREATE TABLE t(a int)");
    execute(&mut holder, "BEGIN; LOCK TABLE t IN SHARE UPDATE EXCLUSIVE MODE");
    execute(&mut s, "BEGIN; ANALYZE (SKIP_LOCKED) t");
    execute(&mut holder, "COMMIT; BEGIN; LOCK TABLE t NOWAIT; COMMIT");
    // A lock the caller took itself survives the skipped ANALYZE.
    execute(&mut s, "LOCK TABLE t IN ACCESS SHARE MODE");
    execute(&mut holder, "BEGIN; LOCK TABLE t IN SHARE UPDATE EXCLUSIVE MODE");
    execute(&mut s, "ANALYZE (SKIP_LOCKED) t");
    execute(&mut holder, "COMMIT; BEGIN");
    assert_eq!(holder.simple_query("LOCK TABLE t NOWAIT").unwrap_err().sqlstate.code(), "55P03");
}

#[test]
fn vacuum_and_analyze_hold_no_lock_on_a_finished_relation() {
    for command in ["VACUUM a, b", "ANALYZE a, b"] {
        let (db, mut holder) = crate::support::open_main();
        execute(&mut holder, "CREATE TABLE a(x int)");
        execute(&mut holder, "CREATE TABLE b(x int)");
        execute(&mut holder, "BEGIN; LOCK TABLE b IN SHARE UPDATE EXCLUSIVE MODE");
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| execute(&mut session(&db, "main"), command));
            let waiting = "SELECT count(*) FROM pg_locks WHERE relation = 'b'::regclass AND NOT granted";
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while rows(&mut holder, waiting) != vec![vec![Datum::Int8(1)]] {
                assert!(std::time::Instant::now() < deadline, "{command} never waited for b");
                std::thread::yield_now();
            }
            execute(&mut holder, "LOCK TABLE a IN SHARE UPDATE EXCLUSIVE MODE NOWAIT");
            execute(&mut holder, "COMMIT");
            worker.join().unwrap();
        });
    }
}

#[test]
fn multi_relation_vacuum_runs_through_the_extended_protocol() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE a(x int)");
    execute(&mut s, "CREATE TABLE b(x int)");
    execute(&mut s, "INSERT INTO a VALUES (1)");
    s.parse("", "VACUUM (ANALYZE) a, b", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.sync().unwrap();
    assert_eq!(rows(&mut s, "SELECT reltuples FROM pg_class WHERE relname = 'a'"), vec![vec![Datum::Float4(1.0)]]);
}

/// PostgreSQL's isolation tests `vacuum-skip-locked` and `vacuum-concurrent-drop`: only a relation the statement
/// names gets a warning when it is locked, or gone by the time its turn comes.
#[test]
fn only_named_relations_are_reported_as_locked_or_dropped() {
    let (db, mut owner) = crate::support::open_main();
    let mut maintainer = session(&db, "main");
    let messages = |s: &mut pgarbor::Session, sql: &str| -> Vec<String> {
        s.simple_query(sql).unwrap()[0].notices.iter().map(|n| n.message.clone()).collect()
    };
    let setup = "DROP TABLE IF EXISTS pp; CREATE TABLE pp(a int) PARTITION BY LIST (a);
         CREATE TABLE p1 PARTITION OF pp FOR VALUES IN (1); CREATE TABLE p2 PARTITION OF pp FOR VALUES IN (2)";
    execute(&mut owner, setup);
    execute(&mut owner, "BEGIN; LOCK p1 IN SHARE MODE");
    assert_eq!(messages(&mut maintainer, "VACUUM (SKIP_LOCKED) pp"), Vec::<String>::new());
    assert_eq!(messages(&mut maintainer, "VACUUM (SKIP_LOCKED) p1, p2"), ["skipping vacuum of \"p1\" --- lock not available"]);
    execute(&mut owner, "ROLLBACK");

    for (sql, expected) in [
        ("VACUUM p1, p2", Some("skipping vacuum of \"p2\" --- relation no longer exists")),
        ("ANALYZE p1, p2", Some("skipping analyze of \"p2\" --- relation no longer exists")),
        ("VACUUM pp", None),
        // Dropped while its own lock is waited for.
        ("VACUUM p2", Some("skipping vacuum of \"p2\" --- relation no longer exists")),
    ] {
        execute(&mut owner, setup);
        execute(&mut owner, "BEGIN; LOCK p1, p2 IN SHARE MODE");
        let said = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let output = session(&db, "main").simple_query(sql).unwrap();
                output[0].notices.iter().map(|n| n.message.clone()).collect::<Vec<_>>()
            });
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            // A timeout is recorded, not asserted: the owner's locks must go before the waiter is joined.
            let mut waited = true;
            while rows(&mut maintainer, "SELECT 1 FROM pg_locks WHERE NOT granted").is_empty() {
                if std::time::Instant::now() >= end {
                    waited = false;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // The waiting session cannot finish while `owner` holds the locks, so they go first, whatever happened above.
            let dropped = if waited { owner.simple_query("DROP TABLE p2").map(drop).map_err(|e| format!("{e:?}")) } else { Ok(()) };
            let _ = owner.simple_query("COMMIT");
            let said = waiting.join().unwrap();
            assert!(waited, "{sql} never waited");
            dropped.unwrap_or_else(|e| panic!("DROP TABLE p2: {e}"));
            said
        });
        assert_eq!(said, Vec::from_iter(expected), "{sql}");
    }
}

/// Values from PostgreSQL 18.6: rights are checked per relation when its turn comes, and column names after them.
#[test]
fn vacuum_checks_rights_of_each_partition_and_of_the_database_owner() {
    let (_db, mut s) = crate::support::open_main();
    let messages = |s: &mut pgarbor::Session, sql: &str| -> Vec<String> {
        s.simple_query(sql).unwrap()[0].notices.iter().map(|n| n.message.clone()).collect()
    };
    execute(
        &mut s,
        "CREATE ROLE ra; CREATE ROLE rb; CREATE TABLE par(a int) PARTITION BY LIST (a); CREATE TABLE solo(a int);
         CREATE TABLE par1 PARTITION OF par FOR VALUES IN (1); CREATE INDEX soloi ON solo(a); CREATE SEQUENCE sq;
         ALTER TABLE par OWNER TO ra; ALTER TABLE par1 OWNER TO rb",
    );
    let not_a_table = |name: &str| format!("skipping \"{name}\" --- cannot vacuum non-tables or special system tables");
    assert_eq!(messages(&mut s, "VACUUM soloi, sq"), [not_a_table("soloi"), not_a_table("sq")]);
    execute(&mut s, "SET ROLE ra");
    assert_eq!(messages(&mut s, "VACUUM ANALYZE par"), ["permission denied to vacuum \"par1\", skipping it"]);
    assert_eq!(messages(&mut s, "ANALYZE solo(nosuch)"), ["permission denied to analyze \"solo\", skipping it"]);
    assert_eq!(messages(&mut s, "VACUUM sq"), ["permission denied to vacuum \"sq\", skipping it"]);
    assert_eq!(
        messages(&mut s, "VACUUM ANALYZE ONLY par"),
        ["VACUUM ONLY of partitioned table \"par\" has no effect"]
    );
    execute(&mut s, "RESET ROLE; ALTER DATABASE postgres OWNER TO rb; SET ROLE rb");
    assert_eq!(messages(&mut s, "VACUUM par, solo"), Vec::<String>::new());
    assert_eq!(messages(&mut s, "VACUUM pg_authid"), ["permission denied to vacuum \"pg_authid\", skipping it"]);
}

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|mut r| match r.remove(0) {
            Datum::Text(t) => t,
            other => panic!("expected text EXPLAIN line, got {other:?}"),
        })
        .collect()
}

fn shared_buffers(lines: &[String]) -> u64 {
    lines
        .iter()
        .filter_map(|l| l.trim().strip_prefix("Buffers: shared "))
        .next()
        .map(|rest| {
            let mut total = 0u64;
            for part in rest.split_whitespace() {
                if let Some(n) = part.strip_prefix("hit=").or_else(|| part.strip_prefix("read=")) {
                    total += n.parse::<u64>().unwrap_or(0);
                }
            }
            total
        })
        .unwrap_or(0)
}

#[test]
fn index_only_scan_after_single_update_uses_incremental_visibility() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE ios(id int PRIMARY KEY, v text)");
    execute(&mut s, "INSERT INTO ios SELECT g, 'x' FROM generate_series(1, 5000) g");
    execute(&mut s, "VACUUM ANALYZE ios");
    execute(&mut s, "UPDATE ios SET v = 'y' WHERE id = 1");

    // id 10..20 share heap page 0 with updated row id=1, so PG fetches all 11 (but still avoids full survey).
    let dirty_plan = explain_lines(
        &mut s,
        "EXPLAIN (ANALYZE, BUFFERS) SELECT id FROM ios WHERE id BETWEEN 10 AND 20",
    );
    let dirty_text = dirty_plan.join("\n");
    assert!(dirty_text.contains("Index Only Scan"), "{dirty_text}");
    let dirty_buffers = shared_buffers(&dirty_plan);
    assert!(dirty_buffers < 30, "expected < 30 buffers (was 107), got {dirty_buffers}:\n{dirty_text}");

    // id 1000..1010 sit on an untouched all-visible page: Heap Fetches: 0 and far fewer than 107 buffers
    // (16 hits = 5 minimal B+tree lookups: index range, spc:, vis:, dirty row 1, new-row probe >= 5001).
    let clean_plan = explain_lines(
        &mut s,
        "EXPLAIN (ANALYZE, BUFFERS) SELECT id FROM ios WHERE id BETWEEN 1000 AND 1010",
    );
    let clean_text = clean_plan.join("\n");
    assert!(clean_text.contains("Index Only Scan"), "{clean_text}");
    assert!(clean_text.contains("Heap Fetches: 0"), "{clean_text}");
    let clean_buffers = shared_buffers(&clean_plan);
    assert!(clean_buffers <= 20, "expected <= 20 buffers (was 107), got {clean_buffers}:\n{clean_text}");

    // Full index-only scan must still upgrade `Incremental` to compute exact dead/dirty heap fetches.
    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
    let full_plan = explain_lines(&mut s, "EXPLAIN (ANALYZE, BUFFERS) SELECT id FROM ios");
    let full_text = full_plan.join("\n");
    let fetches: u64 = full_plan
        .iter()
        .find_map(|l| l.trim().strip_prefix("Heap Fetches: "))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("missing Heap Fetches in:\n{full_text}"));
    assert!(fetches > 0, "expected full IOS to report dirty page heap fetches:\n{full_text}");
}

#[test]
fn selective_gist_index_only_scan_short_circuits_null_and_presence() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE geo(id int, p point)");
    execute(
        &mut s,
        "INSERT INTO geo SELECT g, CASE WHEN g = 1 THEN NULL ELSE point(g, g) END FROM generate_series(1, 2000) g",
    );
    execute(&mut s, "CREATE INDEX geo_p ON geo USING gist (p)");
    execute(&mut s, "VACUUM ANALYZE geo");
    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off");

    let full_plan = explain_lines(&mut s, "EXPLAIN (ANALYZE, BUFFERS) SELECT p FROM geo");
    let full_bufs = shared_buffers(&full_plan);

    // Strict operator with runtime NULL operand (InitPlan prevents constant folding) returns 0 rows
    // without scanning index entries.
    let null_op_sql = "SELECT p FROM geo WHERE p <@ (SELECT NULL::box)";
    assert_eq!(rows(&mut s, null_op_sql), Vec::<Vec<Datum>>::new());
    let null_op_plan = explain_lines(&mut s, &format!("EXPLAIN (ANALYZE, BUFFERS) {null_op_sql}"));
    assert!(
        null_op_plan.iter().any(|l| l.contains("Index Only Scan")),
        "{null_op_plan:#?}"
    );
    let null_op_bufs = shared_buffers(&null_op_plan);
    assert!(
        null_op_bufs < full_bufs,
        "expected NULL operand IOS ({null_op_bufs}) < full scan ({full_bufs}):\n{}",
        null_op_plan.join("\n")
    );

    // IS NULL narrows `HeldRows` to `ABSENT` entries only.
    let is_null_sql = "SELECT p FROM geo WHERE p IS NULL";
    assert_eq!(rows(&mut s, is_null_sql), vec![vec![Datum::Null]]);
    let is_null_plan = explain_lines(&mut s, &format!("EXPLAIN (ANALYZE, BUFFERS) {is_null_sql}"));
    assert!(
        is_null_plan.iter().any(|l| l.contains("Index Only Scan")),
        "{is_null_plan:#?}"
    );
    let is_null_bufs = shared_buffers(&is_null_plan);
    assert!(
        is_null_bufs < full_bufs,
        "expected IS NULL IOS ({is_null_bufs}) < full scan ({full_bufs}):\n{}",
        is_null_plan.join("\n")
    );

    // Hash index lookup remains exact.
    execute(&mut s, "CREATE TABLE h(k int, v text)");
    execute(&mut s, "INSERT INTO h SELECT g, 'v' || g FROM generate_series(1, 200) g");
    execute(&mut s, "CREATE INDEX h_k ON h USING hash (k)");
    execute(&mut s, "VACUUM ANALYZE h");
    assert_eq!(rows(&mut s, "SELECT v FROM h WHERE k = 42"), vec![vec![Datum::text("v42")]]);
}
