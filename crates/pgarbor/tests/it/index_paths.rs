//! Plans that read a table by an index or a ctid, the order of filter conditions, and conditions ahead of row security:
//! what PostgreSQL 18.6 shows for the same tables.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn plan(s: &mut Session, query: &str) -> Vec<String> {
    let lines = rows(s, &format!("EXPLAIN (COSTS OFF) {query}"));
    lines
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text: {other:?}"),
        })
        .collect()
}

fn shows(s: &mut Session, query: &str, expected: &[&str]) {
    assert_eq!(plan(s, query), expected, "{query}");
}

fn count(s: &mut Session, query: &str) -> i64 {
    match rows(s, query)[..] {
        [ref r] => match r[0] {
            Datum::Int8(n) => n,
            ref other => panic!("expected a count: {other:?}"),
        },
        ref other => panic!("expected one row: {other:?}"),
    }
}

fn tables(s: &mut Session) {
    for sql in [
        "CREATE TABLE t (a int, b int, c text, d int, tags int[])",
        "INSERT INTO t SELECT g, g % 100, 'c' || g % 10, g % 7, array[g % 50, g] FROM generate_series(1, 10000) g",
        "CREATE INDEX t_a ON t (a)",
        "CREATE INDEX t_b_d ON t (b, d)",
        "CREATE INDEX t_tags ON t USING gin (tags)",
        "CREATE INDEX t_hash ON t USING hash (d)",
        "CREATE TABLE u (a int PRIMARY KEY, k int)",
        "INSERT INTO u SELECT g, g * 7 FROM generate_series(1, 1000) g",
        "CREATE TABLE few (r tid, k int)",
        "INSERT INTO few SELECT ctid, a FROM t WHERE a IN (5, 77, 9000)",
        "CREATE FUNCTION costly(int) RETURNS bool LANGUAGE plpgsql AS 'begin return $1 is not null; end'",
        "ANALYZE t",
        "ANALYZE u",
        "ANALYZE few",
    ] {
        execute(s, sql);
    }
}

#[test]
fn index_order_replaces_a_sort() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(&mut s, "SELECT a FROM t ORDER BY a LIMIT 5", &["Limit", "  ->  Index Only Scan using t_a on t"]);
    shows(&mut s, "SELECT * FROM t ORDER BY a DESC LIMIT 5", &["Limit", "  ->  Index Scan Backward using t_a on t"]);
    shows(&mut s, "SELECT * FROM t ORDER BY a", &["Index Scan using t_a on t"]);
    // A column that an equality fixes needs no sort.
    execute(&mut s, "SET enable_seqscan = off");
    shows(&mut s, "SELECT * FROM t WHERE a = 5 ORDER BY a", &["Index Scan using t_a on t", "  Index Cond: (a = 5)"]);
    shows(
        &mut s,
        "SELECT * FROM t WHERE b = 5 ORDER BY b",
        &["Bitmap Heap Scan on t", "  Recheck Cond: (b = 5)", "  ->  Bitmap Index Scan on t_b_d", "        Index Cond: (b = 5)"],
    );
    let first = rows(&mut s, "SELECT a FROM t ORDER BY a DESC LIMIT 2");
    assert_eq!(first, vec![vec![Datum::Int4(10000)], vec![Datum::Int4(9999)]]);
}

#[test]
fn min_and_max_read_one_entry() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(
        &mut s,
        "SELECT min(a), max(a) FROM t",
        &[
            "Result",
            "  InitPlan 1",
            "    ->  Limit",
            "          ->  Index Only Scan using t_a on t",
            "                Index Cond: (a IS NOT NULL)",
            "  InitPlan 2",
            "    ->  Limit",
            "          ->  Index Only Scan Backward using t_a on t t_1",
            "                Index Cond: (a IS NOT NULL)",
        ],
    );
    let found = rows(&mut s, "SELECT min(a), max(a), (SELECT max(a) FROM t WHERE a < 100) FROM t");
    assert_eq!(found, vec![vec![Datum::Int4(1), Datum::Int4(10000), Datum::Int4(99)]]);
    let none = rows(&mut s, "SELECT min(a) FROM t WHERE a > 10000");
    assert_eq!(none, vec![vec![Datum::Null]]);
}

#[test]
fn a_bitmap_combines_index_methods() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    let query = "SELECT * FROM t WHERE tags @> array[7] AND b = 7";
    shows(
        &mut s,
        query,
        &[
            "Bitmap Heap Scan on t",
            "  Recheck Cond: ((b = 7) AND (tags @> '{7}'::integer[]))",
            "  ->  BitmapAnd",
            "        ->  Bitmap Index Scan on t_b_d",
            "              Index Cond: (b = 7)",
            "        ->  Bitmap Index Scan on t_tags",
            "              Index Cond: (tags @> '{7}'::integer[])",
        ],
    );
    assert_eq!(rows(&mut s, query).len(), 100);
}

#[test]
fn row_comparisons_are_index_conditions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(
        &mut s,
        "SELECT * FROM t WHERE (b, d) > (98, 2)",
        &[
            "Bitmap Heap Scan on t",
            "  Recheck Cond: (ROW(b, d) > ROW(98, 2))",
            "  ->  Bitmap Index Scan on t_b_d",
            "        Index Cond: (ROW(b, d) > ROW(98, 2))",
        ],
    );
    shows(
        &mut s,
        "SELECT * FROM t WHERE (a, b) > (9990, 2)",
        &["Index Scan using t_a on t", "  Index Cond: (a >= 9990)", "  Filter: (ROW(a, b) > ROW(9990, 2))"],
    );
    shows(
        &mut s,
        "SELECT * FROM t WHERE (9990, 2) <= (a, b)",
        &["Index Scan using t_a on t", "  Index Cond: (a >= 9990)", "  Filter: (ROW(9990, 2) <= ROW(a, b))"],
    );
}

#[test]
fn row_comparisons_find_the_same_rows_by_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE rc (a int, b int, c text)",
        "INSERT INTO rc SELECT nullif(g % 6, 5), nullif(g % 4, 3), chr(97 + g % 3) FROM generate_series(0, 35) g",
        "CREATE INDEX rc_abc ON rc (a, b DESC, c)",
        "CREATE INDEX rc_b ON rc (b)",
    ] {
        execute(&mut s, sql);
    }
    for off in ["enable_seqscan", "enable_indexscan"] {
        execute(&mut s, &format!("SET {off} = off"));
        for (condition, expected) in [
            ("(a, b) > (2, 1)", 15),
            ("(a, b) <= (2, 1)", 15),
            ("(2, 1) > (a, b)", 15),
            ("(a, b, c) >= (2, 1, 'b')", 15),
            ("(a, b) > (2, null)", 12),
            ("(a, b) < (null, 1)", 0),
            ("(b, a) > (0, 3)", 21),
            ("(a, c) < (3, 'b') AND (a, b) > (0, 1)", 21),
        ] {
            assert_eq!(count(&mut s, &format!("SELECT count(*) FROM rc WHERE {condition}")), expected, "{condition}, {off} off");
        }
        assert_eq!(count(&mut s, "SELECT count(*) FROM rc r JOIN rc s ON (r.a, r.b) < (s.a, s.b)"), 387, "{off} off");
        execute(&mut s, &format!("RESET {off}"));
    }
}

#[test]
fn a_join_on_ctid_looks_rows_up() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(
        &mut s,
        "SELECT t.a FROM few JOIN t ON t.ctid = few.r",
        &["Nested Loop", "  ->  Seq Scan on few", "  ->  Tid Scan on t", "        TID Cond: (ctid = few.r)"],
    );
    shows(
        &mut s,
        "SELECT t.a FROM few LEFT JOIN t ON t.ctid = few.r AND t.d > few.k",
        &[
            "Nested Loop Left Join",
            "  ->  Seq Scan on few",
            "  ->  Tid Scan on t",
            "        TID Cond: (ctid = few.r)",
            "        Filter: (d > few.k)",
        ],
    );
    let found = rows(&mut s, "SELECT t.a FROM few JOIN t ON t.ctid = few.r ORDER BY 1");
    assert_eq!(found, vec![vec![Datum::Int4(5)], vec![Datum::Int4(77)], vec![Datum::Int4(9000)]]);
}

#[test]
fn a_ctid_range_finds_the_rows_in_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int)");
    execute(&mut s, "INSERT INTO r SELECT generate_series(1, 2000)");
    shows(
        &mut s,
        "SELECT ctid FROM r WHERE ctid >= '(1,0)' AND '(2,0)' > ctid",
        &["Tid Range Scan on r", "  TID Cond: ((ctid >= '(1,0)'::tid) AND ('(2,0)'::tid > ctid))"],
    );
    execute(&mut s, "SET enable_seqscan = off");
    // Before any row moved, with new versions of some rows in this transaction, and once they are committed.
    let changes = ["SELECT 1", "BEGIN; UPDATE r SET a = -a WHERE a % 500 = 3", "COMMIT", "DELETE FROM r WHERE a = 700", "VACUUM FULL r"];
    for change in changes {
        execute(&mut s, change);
        for condition in [
            "ctid < '(1,3)'",
            "ctid <= '(1,3)'",
            "ctid > '(1,3)'",
            "ctid >= '(1,3)' AND ctid < '(3,0)'",
            "ctid > '(1,60000)' AND ctid <= '(2,60000)'",
            "ctid < '(0,1)'",
            "ctid > '(3,0)' AND ctid < '(2,0)'",
        ] {
            let list = format!("SELECT ctid::text, a FROM r WHERE {condition}");
            assert!(plan(&mut s, &list).iter().any(|l| l.contains("Tid Range Scan")), "{condition}");
            let mut found = rows(&mut s, &list);
            // The same rows by a condition that no scan answers.
            let mut all = rows(&mut s, &list.replace("ctid <", "ctid::text::tid <").replace("ctid >", "ctid::text::tid >"));
            let key = |r: &Vec<Datum>| format!("{r:?}");
            found.sort_by_key(key);
            all.sort_by_key(key);
            assert_eq!(found, all, "{condition} after {change}");
        }
    }
}

#[test]
fn cheap_conditions_are_tested_first() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(
        &mut s,
        "SELECT * FROM t WHERE costly(b) AND c = 'c1' AND b + 1 = 3",
        &["Seq Scan on t", "  Filter: ((c = 'c1'::text) AND ((b + 1) = 3) AND costly(b))"],
    );
    shows(
        &mut s,
        "SELECT b, count(*) FROM t GROUP BY b HAVING costly(b) AND count(*) > 3",
        &["HashAggregate", "  Group Key: b", "  Filter: ((count(*) > 3) AND costly(b))", "  ->  Seq Scan on t"],
    );
}

#[test]
fn nested_loops_look_rows_up_where_that_is_cheaper() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    shows(
        &mut s,
        "SELECT t.c FROM few JOIN t ON t.a = few.k AND t.d <> few.k",
        &[
            "Nested Loop",
            "  ->  Seq Scan on few",
            "  ->  Index Scan using t_a on t",
            "        Index Cond: (a = few.k)",
            "        Filter: (d <> few.k)",
        ],
    );
    shows(
        &mut s,
        "SELECT few.k FROM few WHERE EXISTS (SELECT 1 FROM t WHERE t.a = few.k)",
        &[
            "Nested Loop Semi Join",
            "  ->  Seq Scan on few",
            "  ->  Index Only Scan using t_a on t",
            "        Index Cond: (a = few.k)",
        ],
    );
    shows(
        &mut s,
        "SELECT * FROM t JOIN u ON t.a = u.k",
        &["Hash Join", "  Hash Cond: (t.a = u.k)", "  ->  Seq Scan on t", "  ->  Hash", "        ->  Seq Scan on u"],
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM t JOIN u ON t.a = u.k"), 1000);
}

#[test]
fn a_simple_case_over_a_column_waits_for_the_policies() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE reader",
        "CREATE TABLE cased (a int, b int)",
        "INSERT INTO cased SELECT g, g FROM generate_series(1, 10) g",
        "CREATE TABLE seen (a int)",
        "ALTER TABLE cased ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON cased USING (b % 2 = 0)",
        "CREATE SCHEMA own",
        "CREATE FUNCTION own.same(int, int) RETURNS bool LANGUAGE plpgsql COST 0.1 \
         AS 'begin insert into public.seen values ($1); return false; end'",
        "CREATE OPERATOR own.= (FUNCTION = own.same, LEFTARG = int, RIGHTARG = int)",
        "GRANT ALL ON cased, seen TO reader",
        "GRANT USAGE ON SCHEMA own TO reader",
        "SET ROLE reader",
        "SET search_path = own, pg_catalog, public",
    ] {
        execute(&mut s, sql);
    }
    // The comparison reads the column through the operand of the CASE, not by its name.
    assert_eq!(count(&mut s, "SELECT count(*) FROM cased WHERE CASE a WHEN 0 THEN false ELSE true END"), 5);
    assert_eq!(count(&mut s, "SELECT count(*) FROM seen"), 5);
    assert_eq!(count(&mut s, "SELECT count(*) FROM seen WHERE a % 2 <> 0"), 0);
}

#[test]
fn nothing_that_leaks_sees_a_row_before_its_policies() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE reader",
        "CREATE TABLE rl (a int, b int, c text)",
        "INSERT INTO rl SELECT g, g % 10, 'c' || g FROM generate_series(1, 1000) g",
        "CREATE INDEX rl_a ON rl (a)",
        "CREATE INDEX rl_c ON rl (c text_pattern_ops)",
        "CREATE TABLE seen (a int)",
        "ALTER TABLE rl ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p1 ON rl USING (b % 2 = 0)",
        "CREATE POLICY p2 ON rl AS RESTRICTIVE USING (b < 8)",
        "CREATE FUNCTION leaky(int) RETURNS bool LANGUAGE plpgsql COST 1 AS 'begin insert into seen values ($1); return true; end'",
        "CREATE FUNCTION sealed(int) RETURNS bool LANGUAGE plpgsql COST 1 LEAKPROOF AS 'begin return true; end'",
        "ANALYZE rl",
        "GRANT ALL ON rl, seen TO reader",
        "SET ROLE reader",
    ] {
        execute(&mut s, sql);
    }
    shows(
        &mut s,
        "SELECT * FROM rl WHERE a = 4",
        &["Index Scan using rl_a on rl", "  Index Cond: (a = 4)", "  Filter: ((b < 8) AND ((b % 2) = 0))"],
    );
    shows(
        &mut s,
        "SELECT * FROM rl WHERE c <> 'x' AND leaky(a)",
        &["Seq Scan on rl", "  Filter: ((b < 8) AND (c <> 'x'::text) AND ((b % 2) = 0) AND leaky(a))"],
    );
    shows(
        &mut s,
        "SELECT * FROM rl WHERE sealed(a) AND c <> 'x'",
        &["Seq Scan on rl", "  Filter: ((b < 8) AND sealed(a) AND (c <> 'x'::text) AND ((b % 2) = 0))"],
    );
    // LIKE is not leakproof, so the index on c is of no use.
    shows(
        &mut s,
        "SELECT * FROM rl WHERE c LIKE 'c4%' AND a < 900",
        &["Seq Scan on rl", "  Filter: ((b < 8) AND (a < 900) AND ((b % 2) = 0) AND (c ~~ 'c4%'::text))"],
    );
    shows(
        &mut s,
        "SELECT * FROM rl WHERE a = 4 FOR UPDATE",
        &[
            "LockRows",
            "  ->  Index Scan using rl_a on rl",
            "        Index Cond: (a = 4)",
            "        Filter: ((b < 8) AND ((b % 2) = 0))",
        ],
    );
    shows(
        &mut s,
        "UPDATE rl SET c = 'y' WHERE a = 4 AND leaky(b)",
        &[
            "Update on rl",
            "  ->  Index Scan using rl_a on rl",
            "        Index Cond: (a = 4)",
            "        Filter: ((b < 8) AND ((b % 2) = 0) AND leaky(b))",
        ],
    );
    // 5 fails the permissive policy, 8 the restrictive one.
    assert_eq!(count(&mut s, "SELECT count(*) FROM rl WHERE a IN (4, 5, 8) AND leaky(a)"), 1);
    assert_eq!(rows(&mut s, "SELECT a FROM seen"), vec![vec![Datum::Int4(4)]]);
}

/// Equal keys of rows the index was built over come in row order also from a backward scan (a posting list in
/// PostgreSQL); those inserted later come first, newest first.
#[test]
fn a_backward_scan_returns_a_posting_list_in_row_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (k int, t int)",
        "INSERT INTO p VALUES (1, 1), (NULL, 2), (1, 3), (NULL, 4)",
        "CREATE INDEX p_k ON p (k)",
        "INSERT INTO p VALUES (1, 5), (1, 6)",
        "SET enable_seqscan = off",
        "SET enable_bitmapscan = off",
        "SET enable_sort = off",
    ] {
        execute(&mut s, sql);
    }
    let order: Vec<Datum> = rows(&mut s, "SELECT t FROM p ORDER BY k DESC").into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(order, [2, 4, 6, 5, 1, 3].map(Datum::Int4));
}

#[test]
fn delete_using_joins_without_an_index_to_look_up() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE producers (id int PRIMARY KEY, name text)",
        "CREATE TABLE films (id int PRIMARY KEY, producer_id int)",
        "INSERT INTO producers VALUES (1, 'foo'), (2, 'bar')",
        "INSERT INTO films VALUES (10, 1), (11, 2), (12, 1)",
        "DELETE FROM films USING producers WHERE producer_id = producers.id AND producers.name = 'foo'",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT id FROM films"), [[Datum::Int4(11)]]);
}

#[test]
fn for_update_under_row_security_locks_the_rows_it_returns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE reader",
        "CREATE TABLE held (a int PRIMARY KEY, b int)",
        "INSERT INTO held VALUES (1, 0), (2, 1), (3, 0)",
        "ALTER TABLE held ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY even ON held USING (b = 0)",
        "GRANT ALL ON held TO reader",
        "SET ROLE reader",
        "BEGIN",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT a FROM held WHERE a < 3 FOR UPDATE"), [[Datum::Int4(1)]]);
    let mut other = session(&db, "main");
    let taken = other.simple_query("SELECT a FROM held WHERE a = 1 FOR UPDATE NOWAIT").expect_err("the row is locked");
    assert_eq!(taken.sqlstate.0, *b"55P03", "{taken:?}");
    // The hidden row and the row outside the condition stay free.
    assert_eq!(rows(&mut other, "SELECT a FROM held WHERE a > 1 ORDER BY a FOR UPDATE NOWAIT").len(), 2);
    execute(&mut s, "COMMIT");
}

#[test]
fn for_update_of_a_table_on_the_swapped_side_of_a_hash_join() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE s (id int, b int)", "CREATE TABLE u (id int)", "INSERT INTO s VALUES (1, 1), (2, 2), (3, 3)", "INSERT INTO u VALUES (2)", "BEGIN"] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT s.id FROM s JOIN u ON s.id = u.id FOR UPDATE OF s"), [[Datum::Int4(2)]]);
    let mut other = session(&db, "main");
    let taken = other.simple_query("SELECT id FROM s WHERE id = 2 FOR UPDATE NOWAIT").expect_err("the row is locked");
    assert_eq!(taken.sqlstate.0, *b"55P03", "{taken:?}");
    execute(&mut s, "COMMIT");
}

#[test]
fn with_queries_read_from_lateral_and_correlated_sub_selects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE s (id int, a int)");
    execute(&mut s, "INSERT INTO s VALUES (1, 1), (2, 1), (3, 2)");
    let lateral = "WITH w AS (SELECT * FROM s) SELECT x.id, y.id FROM s x, LATERAL (SELECT w.id FROM w WHERE w.a = x.a) y ORDER BY 1, 2";
    assert_eq!(rows(&mut s, lateral).len(), 5);
    let twice = "SELECT (WITH w AS (SELECT * FROM s y WHERE y.a = x.a) SELECT count(*) FROM w p, w q) FROM s x ORDER BY x.id";
    assert_eq!(rows(&mut s, twice), [4, 4, 1].map(|n| [Datum::Int8(n)]));
}

#[test]
fn gist_and_hash_indexes_are_scanned_row_by_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (p point)");
    execute(&mut s, "INSERT INTO g SELECT point(i, i) FROM generate_series(1, 100) i");
    execute(&mut s, "CREATE INDEX g_p ON g USING gist (p)");
    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_bitmapscan = off");
    let nearest = "SELECT p::text FROM g WHERE p <@ box(point(0,0), point(5,5)) ORDER BY point(9,9) <-> p";
    shows(&mut s, nearest, &[
        "Index Only Scan using g_p on g",
        "  Index Cond: (p <@ '(5,5),(0,0)'::box)",
        "  Order By: (p <-> '(9,9)'::point)",
    ]);
    let found: Vec<_> = rows(&mut s, nearest).into_iter().flatten().collect();
    assert_eq!(found, ["(5,5)", "(4,4)", "(3,3)", "(2,2)", "(1,1)"].map(|p| Datum::Text(p.into())));
    execute(&mut s, "CREATE TABLE h (a int, b int)");
    execute(&mut s, "CREATE INDEX h_a ON h USING hash (a)");
    shows(&mut s, "SELECT * FROM h WHERE a = 1", &["Index Scan using h_a on h", "  Index Cond: (a = 1)"]);
}

/// The join planner is offered the row-by-row scans of hash and GiST indexes, with the values of outer rows.
#[test]
fn a_join_searches_a_hash_index_for_the_values_of_the_outer_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (a int, b int)");
    execute(&mut s, "INSERT INTO big SELECT i, i FROM generate_series(1, 10000) i");
    execute(&mut s, "CREATE INDEX big_a ON big USING hash (a)");
    execute(&mut s, "CREATE TABLE few (a int)");
    execute(&mut s, "INSERT INTO few VALUES (5), (7)");
    execute(&mut s, "ANALYZE");
    execute(&mut s, "SET enable_bitmapscan = off");
    let join = "SELECT big.b FROM few, big WHERE big.a = few.a";
    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = off");
    shows(&mut s, join, &[
        "Nested Loop",
        "  ->  Seq Scan on few",
        "  ->  Index Scan using big_a on big",
        "        Index Cond: (a = few.a)",
    ]);
    let mut found: Vec<_> = rows(&mut s, join).into_iter().flatten().collect();
    found.sort_by_key(|d| format!("{d:?}"));
    assert_eq!(found, [Datum::Int4(5), Datum::Int4(7)]);
}
