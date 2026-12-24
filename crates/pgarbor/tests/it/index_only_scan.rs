//! Index-only scans and the choice between scans by cost: the plans of PostgreSQL 18.6, and rows that never
//! differ from those of the table.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn text(d: &Datum) -> String {
    match d {
        Datum::Text(line) => line.clone(),
        other => panic!("expected text: {other:?}"),
    }
}

fn explain(s: &mut Session, options: &str, query: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN ({options}) {query}")).iter().map(|r| text(&r[0])).collect()
}

fn plan(s: &mut Session, query: &str) -> Vec<String> {
    explain(s, "COSTS OFF", query)
}

/// Run `query` with index-only scans and without any index: `EXPLAIN` shows the first, both agree.
fn same_rows(s: &mut Session, query: &str) {
    execute(s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
    let shown = plan(s, query);
    assert!(shown.iter().any(|l| l.contains("Index Only Scan")), "{query}: {shown:#?}");
    let mut fast = rows(s, query);
    execute(s, "RESET enable_seqscan; RESET enable_bitmapscan; SET enable_indexscan = off; SET enable_bitmapscan = off");
    let shown = plan(s, query);
    assert!(!shown.iter().any(|l| l.contains("Index")), "{query}: {shown:#?}");
    let mut slow = rows(s, query);
    execute(s, "RESET enable_indexscan; RESET enable_bitmapscan");
    let key = |r: &Vec<Datum>| format!("{r:?}");
    fast.sort_by_key(key);
    slow.sort_by_key(key);
    // The printed form, as NaN does not equal itself and -0 equals 0.
    assert_eq!(format!("{fast:?}"), format!("{slow:?}"), "{query}");
}

fn table(s: &mut Session) {
    for sql in [
        "CREATE TABLE io (a int, b int, c numeric, d text, e text, PRIMARY KEY (a))",
        "INSERT INTO io SELECT g, g % 10, g / 4.0, 'd' || g, 'e' || g FROM generate_series(1, 1000) g",
        "CREATE INDEX io_b ON io (b) INCLUDE (c, d)",
        "CREATE INDEX io_c ON io (c)",
        "VACUUM ANALYZE io",
    ] {
        execute(s, sql);
    }
}

#[test]
fn chosen_where_the_index_holds_every_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    for (query, lines) in [
        ("SELECT a FROM io WHERE a = 7", vec!["Index Only Scan using io_pkey on io", "  Index Cond: (a = 7)"]),
        ("SELECT d FROM io WHERE a = 7", vec!["Index Scan using io_pkey on io", "  Index Cond: (a = 7)"]),
        ("SELECT io FROM io WHERE a = 3", vec!["Index Scan using io_pkey on io", "  Index Cond: (a = 3)"]),
        ("SELECT ctid, a FROM io WHERE a = 3", vec!["Index Scan using io_pkey on io", "  Index Cond: (a = 3)"]),
        ("SELECT b, d FROM io WHERE b = 3", vec!["Index Only Scan using io_b on io", "  Index Cond: (b = 3)"]),
        ("SELECT c FROM io WHERE c = 1.5", vec!["Index Only Scan using io_c on io", "  Index Cond: (c = 1.5)"]),
        ("SELECT a FROM io WHERE a < 900", vec!["Seq Scan on io", "  Filter: (a < 900)"]),
        ("SELECT count(*) FROM io", vec!["Aggregate", "  ->  Seq Scan on io"]),
        (
            "SELECT a FROM io WHERE a = 3 AND e = 'x'",
            vec!["Index Scan using io_pkey on io", "  Index Cond: (a = 3)", "  Filter: (e = 'x'::text)"],
        ),
        (
            "SELECT a FROM io WHERE a = 3 FOR UPDATE",
            vec!["LockRows", "  ->  Index Scan using io_pkey on io", "        Index Cond: (a = 3)"],
        ),
    ] {
        assert_eq!(plan(&mut s, query), lines, "{query}");
    }
    assert_eq!(
        explain(&mut s, "COSTS OFF, VERBOSE", "SELECT b, c FROM io WHERE b = 3 AND d > 'd5'"),
        [
            "Index Only Scan using io_b on public.io",
            "  Output: b, c",
            "  Index Cond: (io.b = 3)",
            "  Filter: (io.d > 'd5'::text)",
        ]
    );
    execute(&mut s, "SET enable_indexonlyscan = off; SET enable_bitmapscan = off");
    assert_eq!(plan(&mut s, "SELECT a FROM io WHERE a = 7")[0], "Index Scan using io_pkey on io");
}

#[test]
fn a_partial_index_covers_the_condition_it_guarantees() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (a int, b int, c text)",
        "INSERT INTO p SELECT g, g % 5, 'c' || g FROM generate_series(1, 2000) g",
        "CREATE INDEX p_part ON p (a) WHERE b = 1",
        "ANALYZE p",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(plan(&mut s, "SELECT a FROM p WHERE b = 1"), ["Index Only Scan using p_part on p"]);
    assert_eq!(plan(&mut s, "SELECT a, b FROM p WHERE b = 1"), ["Index Scan using p_part on p"]);
    // The estimate keeps the condition that the plan no longer tests. PostgreSQL: 400.
    let rows_read = estimate(&mut s, "SELECT a FROM p WHERE b = 1");
    assert!((300.0..500.0).contains(&rows_read), "{rows_read}");
    assert_eq!(plan(&mut s, "SELECT c FROM p WHERE b = 1"), ["Index Scan using p_part on p"]);
    assert_eq!(rows(&mut s, "SELECT count(*), sum(a) FROM p WHERE b = 1"), [[Datum::Int8(400), Datum::Int8(399_400)]]);
}

#[test]
fn heap_fetches_follow_the_visibility_map() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let options = "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF";
    let fetches = |s: &mut Session, query: &str| -> String {
        let shown = explain(s, options, query);
        shown.iter().find(|l| l.contains("Heap Fetches")).unwrap_or_else(|| panic!("{shown:#?}")).trim().to_string()
    };
    execute(&mut s, "CREATE TABLE f (a int PRIMARY KEY, b text); INSERT INTO f SELECT g, 'b' || g FROM generate_series(1, 1000) g");
    execute(&mut s, "ANALYZE f");
    assert_eq!(fetches(&mut s, "SELECT a FROM f WHERE a < 50"), "Heap Fetches: 49");
    execute(&mut s, "VACUUM f");
    assert_eq!(
        explain(&mut s, options, "SELECT a FROM f WHERE a < 50"),
        ["Index Only Scan using f_pkey on f (actual rows=49.00 loops=1)", "  Index Cond: (a < 50)", "  Heap Fetches: 0", "  Index Searches: 1"]
    );
    execute(&mut s, "DELETE FROM f WHERE a = 60");
    assert_eq!(fetches(&mut s, "SELECT a FROM f WHERE a < 50"), "Heap Fetches: 49");
    assert_eq!(fetches(&mut s, "SELECT a FROM f WHERE a BETWEEN 600 AND 620"), "Heap Fetches: 0");
}

/// `Heap Fetches` of index-only scans while another session holds a snapshot, as in PostgreSQL (isolation test
/// `horizons` and more).
#[test]
fn dead_rows_stay_while_a_snapshot_sees_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let mut other = session(&db, "main");
    let fetches = |s: &mut Session, query: &str| -> i64 {
        let shown = explain(s, "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF", query);
        let line = shown.iter().find_map(|l| l.trim().strip_prefix("Heap Fetches: ")).unwrap_or_else(|| panic!("{shown:#?}"));
        line.parse().unwrap()
    };
    let pages = |s: &mut Session, table: &str| {
        rows(s, &format!("SELECT relpages, relallvisible FROM pg_class WHERE relname = '{table}'"))
    };
    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off");

    execute(&mut s, "CREATE TABLE v (a int PRIMARY KEY, b text) WITH (autovacuum_enabled = off)");
    execute(&mut s, "INSERT INTO v SELECT g, repeat('x', 200) FROM generate_series(1, 1000) g");
    execute(&mut other, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1");
    execute(&mut s, "INSERT INTO v SELECT g, repeat('x', 200) FROM generate_series(1001, 1500) g");
    execute(&mut s, "VACUUM v");
    assert_eq!(pages(&mut s, "v"), [[Datum::Int4(45), Datum::Int4(29)]]);
    assert_eq!(fetches(&mut s, "SELECT a FROM v"), 514);
    assert_eq!(fetches(&mut s, "SELECT a FROM v WHERE a <= 500"), 0);
    assert_eq!(fetches(&mut s, "SELECT a FROM v WHERE a > 1200"), 300);
    execute(&mut s, "DELETE FROM v WHERE a <= 100");
    assert_eq!([fetches(&mut s, "SELECT a FROM v"), fetches(&mut s, "SELECT a FROM v")], [616, 616]);
    execute(&mut s, "VACUUM v");
    assert_eq!(pages(&mut s, "v"), [[Datum::Int4(45), Datum::Int4(26)]]);
    assert_eq!([fetches(&mut s, "SELECT a FROM v"), fetches(&mut s, "SELECT a FROM v")], [616, 616]);
    assert_eq!(fetches(&mut s, "SELECT a FROM v WHERE a BETWEEN 300 AND 500"), 0);
    execute(&mut other, "COMMIT");
    execute(&mut s, "VACUUM v");
    assert_eq!(pages(&mut s, "v"), [[Datum::Int4(45), Datum::Int4(45)]]);
    assert_eq!(fetches(&mut s, "SELECT a FROM v"), 0);

    // Nobody else sees the rows of a temporary table, and a transaction may roll its own deletion back.
    for (persistence, table, after) in [("", "p", [2, 2]), ("TEMPORARY", "t", [2, 0])] {
        execute(&mut s, &format!("CREATE {persistence} TABLE {table} (a int UNIQUE); INSERT INTO {table} VALUES (1), (2)"));
        execute(&mut other, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1");
        let query = format!("SELECT a FROM {table} ORDER BY a");
        assert_eq!([fetches(&mut s, &query), fetches(&mut s, &query)], [2, 2]);
        execute(&mut s, &format!("BEGIN; DELETE FROM {table}"));
        assert_eq!([fetches(&mut s, &query), fetches(&mut s, &query)], [2, 2]);
        execute(&mut s, "COMMIT");
        assert_eq!([fetches(&mut s, &query), fetches(&mut s, &query)], after, "{table}");
        execute(&mut s, &format!("INSERT INTO {table} VALUES (3), (4); DELETE FROM {table}"));
        execute(&mut s, &format!("VACUUM {table}"));
        assert_eq!(fetches(&mut s, &query), if table == "p" { 4 } else { 0 }, "{table}");
        execute(&mut other, "COMMIT");
    }
}

#[test]
fn values_come_back_as_they_were_stored() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE v (n numeric, f float8, p char(5), i interval, t text, k int, j text[])",
        "INSERT INTO v VALUES (1.0, '-0', 'a', '30 days', E'x\\ty', 1, '{a,NULL}'), (1.00, 0, 'a  ', '1 mon', '', 2, '{}'), (NULL, 'NaN', NULL, NULL, NULL, NULL, NULL)",
        "CREATE INDEX v_all ON v (t DESC, n, f, p, i, k) INCLUDE (j)",
    ] {
        execute(&mut s, sql);
    }
    same_rows(&mut s, "SELECT n, f, p, i, t, k, j FROM v");
    same_rows(&mut s, "SELECT n, k FROM v WHERE t = ''");
    // The key stays the same, the stored columns do not.
    execute(&mut s, "UPDATE v SET n = 1.0000 WHERE k = 1");
    execute(&mut s, "UPDATE v SET j = '{changed}' WHERE k = 2");
    same_rows(&mut s, "SELECT n::text, k, j FROM v");
    execute(&mut s, "CREATE UNIQUE INDEX v_k ON v (k) INCLUDE (n)");
    execute(&mut s, "UPDATE v SET n = 7.50 WHERE k = 2");
    same_rows(&mut s, "SELECT k, n::text FROM v WHERE k = 2");
}

#[test]
fn sees_what_its_snapshot_sees() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let mut other = session(&db, "main");
    table(&mut s);
    let query = "SELECT a FROM io WHERE a BETWEEN 1 AND 5 OR a > 998";
    same_rows(&mut s, "SELECT a FROM io WHERE a > 998");
    execute(&mut other, "BEGIN; DELETE FROM io WHERE a = 999; INSERT INTO io VALUES (1001); UPDATE io SET a = 2000 WHERE a = 1000");
    let ints = |s: &mut Session| -> Vec<Vec<Datum>> {
        execute(s, "SET enable_seqscan = off");
        rows(s, "SELECT a FROM io WHERE a > 998 ORDER BY a")
    };
    assert_eq!(ints(&mut s), expected_ids(&[999, 1000]));
    assert_eq!(ints(&mut other), expected_ids(&[1001, 2000]));
    execute(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(ints(&mut s), expected_ids(&[999, 1000]));
    execute(&mut other, "COMMIT");
    assert_eq!(ints(&mut s), expected_ids(&[999, 1000]));
    execute(&mut s, "COMMIT");
    assert_eq!(ints(&mut s), expected_ids(&[1001, 2000]));

    execute(&mut s, "BEGIN; INSERT INTO io VALUES (3000); SAVEPOINT p; DELETE FROM io WHERE a > 998; ROLLBACK TO p");
    assert_eq!(ints(&mut s), expected_ids(&[1001, 2000, 3000]));
    execute(&mut s, "ROLLBACK");
    assert_eq!(ints(&mut s), expected_ids(&[1001, 2000]));
    execute(&mut s, "RESET enable_seqscan");
    assert_eq!(rows(&mut s, query).len(), 7);
}

#[test]
fn under_joins_sub_selects_and_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    table(&mut s);
    for sql in [
        "CREATE TABLE o (id int PRIMARY KEY, v int, w text)",
        "INSERT INTO o SELECT g, g * 3, 'w' || g FROM generate_series(1, 20) g",
        "CREATE TABLE m (k int, x text, y text) PARTITION BY RANGE (k)",
        "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE m2 (y text, x text, k int)",
        "ALTER TABLE m ATTACH PARTITION m2 FOR VALUES FROM (100) TO (200)",
        "INSERT INTO m SELECT g, 'x' || g, 'y' || g FROM generate_series(0, 199) g",
        "CREATE INDEX m_kx ON m (k, x)",
        "ANALYZE",
    ] {
        execute(&mut s, sql);
    }
    for query in [
        "SELECT o.id, o.w, io.a FROM o JOIN io ON io.a = o.v",
        "SELECT o.id, io.a FROM io RIGHT JOIN o ON io.a = o.v AND io.a > 9",
        "SELECT o.id, io.a FROM o LEFT JOIN io ON io.a = o.v + 990",
        "SELECT o.id, (SELECT io.a FROM io WHERE io.a = o.v) FROM o",
        "SELECT o.w FROM o WHERE EXISTS (SELECT 1 FROM io WHERE io.a = o.v AND io.a < 30)",
        "SELECT o.w FROM o WHERE o.v NOT IN (SELECT io.a FROM io WHERE io.a < 30)",
        "SELECT q.b, q.n FROM (SELECT b, count(c) AS n FROM io WHERE b < 4 GROUP BY b) q",
        "SELECT b, max(d) OVER (PARTITION BY b) FROM io WHERE b = 2",
        "SELECT DISTINCT b FROM io UNION ALL SELECT a FROM io WHERE a < 3",
        "SELECT x, k FROM m WHERE k BETWEEN 95 AND 105",
        "SELECT m.x, o.w FROM m JOIN o ON m.k = o.id",
    ] {
        same_rows(&mut s, query);
    }
    // EXPLAIN cannot label a CTE scan yet, so only the rows are checked.
    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
    assert_eq!(
        rows(&mut s, "WITH w AS MATERIALIZED (SELECT a FROM io WHERE a < 9) SELECT count(*), sum(w.a) FROM w JOIN o ON o.id = w.a"),
        rows(&mut s, "SELECT count(*), sum(a) FROM io WHERE a < 9 AND a IN (SELECT id FROM o)")
    );
    execute(&mut s, "RESET enable_seqscan; RESET enable_bitmapscan");
}

/// The row estimate of the plan's first line.
fn estimate(s: &mut Session, query: &str) -> f64 {
    let first = explain(s, "COSTS ON", query).remove(0);
    let rows = first.split("rows=").nth(1).and_then(|r| r.split(' ').next()).unwrap_or_else(|| panic!("{first}"));
    rows.parse().unwrap_or_else(|e| panic!("{first}: {e}"))
}

#[test]
fn small_tables_are_read_whole() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE small (id int PRIMARY KEY, v int); INSERT INTO small SELECT g, g FROM generate_series(1, 50) g");
    // Nobody has counted the rows.
    assert_eq!(plan(&mut s, "SELECT v FROM small WHERE id = 7")[0], "Index Scan using small_pkey on small");
    execute(&mut s, "ANALYZE small");
    assert_eq!(plan(&mut s, "SELECT v FROM small WHERE id = 7"), ["Seq Scan on small", "  Filter: (id = 7)"]);
    execute(&mut s, "SET enable_seqscan = off");
    assert_eq!(plan(&mut s, "SELECT v FROM small WHERE id = 7")[0], "Index Scan using small_pkey on small");
}

#[test]
fn estimates_grow_with_the_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g1 (id int, t text); INSERT INTO g1 SELECT g, 'x' || g FROM generate_series(1, 300) g; ANALYZE g1");
    assert_eq!(estimate(&mut s, "SELECT * FROM g1"), 300.0);
    execute(&mut s, "INSERT INTO g1 SELECT g, 'x' || g FROM generate_series(1, 3000) g");
    let grown = estimate(&mut s, "SELECT * FROM g1");
    // PostgreSQL: 2700.
    assert!((2000.0..4000.0).contains(&grown), "{grown}");
    // Deleted rows leave their pages.
    execute(&mut s, "DELETE FROM g1 WHERE id > 10");
    assert_eq!(estimate(&mut s, "SELECT * FROM g1"), grown);
    execute(&mut s, "VACUUM ANALYZE g1");
    assert!(estimate(&mut s, "SELECT * FROM g1") < 100.0);

    execute(&mut s, "CREATE TABLE g3 (id int PRIMARY KEY); ANALYZE g3");
    assert_eq!(estimate(&mut s, "SELECT * FROM g3"), 1.0);
    execute(&mut s, "INSERT INTO g3 SELECT generate_series(1, 20000)");
    let grown = estimate(&mut s, "SELECT * FROM g3");
    assert!((15_000.0..30_000.0).contains(&grown), "{grown}");
    execute(&mut s, "TRUNCATE g3");
    assert_eq!(estimate(&mut s, "SELECT * FROM g3"), 2550.0);
}

#[test]
fn a_cached_plan_lasts_until_the_table_is_analyzed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE gp (id int PRIMARY KEY, v int)",
        "INSERT INTO gp SELECT g, g FROM generate_series(1, 20) g",
        "ANALYZE gp",
        "SET plan_cache_mode = force_generic_plan",
        "SET enable_bitmapscan = off",
        "PREPARE q AS SELECT v FROM gp WHERE id < 5",
        "EXECUTE q",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q")[0], [Datum::Text("Seq Scan on gp".into())]);
    // EXPLAIN counts the plan it shows.
    let counts = "SELECT generic_plans, custom_plans FROM pg_prepared_statements";
    assert_eq!(rows(&mut s, counts), [[Datum::Int8(2), Datum::Int8(0)]]);
    execute(&mut s, "INSERT INTO gp SELECT g, g FROM generate_series(21, 20000) g; INSERT INTO gp VALUES (0, 0)");
    // The old plan, the new rows.
    assert_eq!(rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q")[0], [Datum::Text("Seq Scan on gp".into())]);
    assert_eq!(rows(&mut s, "EXECUTE q").len(), 5);
    assert_eq!(plan(&mut s, "SELECT v FROM gp WHERE id < 5")[0], "Index Scan using gp_pkey on gp");
    execute(&mut s, "ANALYZE gp");
    assert_eq!(rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE q")[0], [Datum::Text("Index Scan using gp_pkey on gp".into())]);
    assert_eq!(rows(&mut s, "EXECUTE q").len(), 5);
}
