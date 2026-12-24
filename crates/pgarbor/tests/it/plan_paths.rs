//! Plans that are chosen by cost, order and the share of the rows that is read. All plans and rows were recorded from
//! PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

/// `sql` gives as many rows as `expected`, and each has its text.
fn assert_rows(s: &mut Session, sql: &str, expected: &[&str]) {
    let found: Vec<String> = rows(s, sql).iter().map(|row| format!("{row:?}")).collect();
    assert_eq!(found.len(), expected.len(), "{sql}: {found:#?}");
    for (row, text) in found.iter().zip(expected) {
        assert!(row.contains(text), "{sql}: no {text:?} in {found:#?}");
    }
}

/// The plan of `sql` has a line with `text`.
fn assert_lines_in_plan(s: &mut Session, sql: &str, text: &str) {
    let plan = rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"));
    assert!(plan.iter().any(|row| format!("{row:?}").contains(text)), "no {text:?} in {plan:#?}");
}

fn tables(s: &mut Session) {
    for sql in [
        "CREATE TABLE inc (a int, b int, f bool)",
        "INSERT INTO inc SELECT g / 100, -g, g % 2 = 0 FROM generate_series(1, 5000) g",
        "CREATE INDEX inc_a ON inc (a)",
        "CREATE TABLE tree (id int PRIMARY KEY, t text)",
        "CREATE TABLE leaf (PRIMARY KEY (id)) INHERITS (tree)",
        "INSERT INTO tree SELECT g * 2, 'r' FROM generate_series(1, 3000) g",
        "INSERT INTO leaf SELECT g * 2 - 1, 'l' FROM generate_series(1, 3000) g",
        "VACUUM ANALYZE inc",
        "VACUUM ANALYZE tree",
        "VACUUM ANALYZE leaf",
    ] {
        s.simple_query(sql).unwrap();
    }
}

#[test]
fn an_index_that_gives_the_first_key_needs_only_an_incremental_sort() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    assert_rows(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT a, b FROM inc ORDER BY a DESC, b LIMIT 3",
        &["Limit", "->  Incremental Sort", "Sort Key: a DESC, b", "Presorted Key: a\"", "->  Index Scan Backward using inc_a on inc"],
    );
    assert_rows(&mut s, "SELECT a, b FROM inc ORDER BY a DESC, b LIMIT 3", &["-5000", "-4999", "-4998"]);
    assert_rows(&mut s, "SELECT a, b FROM inc ORDER BY a, b LIMIT 3", &["-99", "-98", "-97"]);
}

#[test]
fn sorted_inputs_are_merged() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    assert_rows(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT id, t FROM tree ORDER BY id LIMIT 3",
        &[
            "Limit",
            "->  Merge Append",
            "Sort Key: tree.id",
            "->  Index Scan using tree_pkey on tree tree_1",
            "->  Index Scan using leaf_pkey on leaf tree_2",
        ],
    );
    assert_rows(&mut s, "SELECT id, t FROM tree ORDER BY id LIMIT 3", &["l", "r", "l"]);
    let union = "SELECT * FROM (SELECT id FROM tree UNION ALL SELECT a FROM inc) s ORDER BY id LIMIT 3";
    assert_rows(
        &mut s,
        &format!("EXPLAIN (COSTS OFF) {union}"),
        &[
            "Limit",
            "->  Merge Append",
            "Sort Key: tree.id",
            "->  Index Only Scan using tree_pkey on tree",
            "->  Index Only Scan using leaf_pkey on leaf tree_1",
            "->  Index Only Scan using inc_a on inc",
        ],
    );
    assert_rows(&mut s, union, &["0", "0", "0"]);
}

#[test]
fn conditions_go_into_the_inputs_of_a_union() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    let sql = "SELECT * FROM (SELECT 1 AS k, id FROM ONLY tree UNION ALL SELECT 2, id FROM leaf) s WHERE k = 2 AND id = 5";
    assert_rows(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}"), &["Index Only Scan using leaf_pkey on leaf", "Index Cond: (id = 5)"]);
    assert_rows(&mut s, sql, &["5"]);
    // Not into EXCEPT, where a condition on one side would bring rows back.
    assert_rows(&mut s, "SELECT * FROM (SELECT a FROM inc EXCEPT SELECT id FROM tree) s WHERE a < 3", &["0"]);
}

#[test]
fn every_table_of_a_tree_is_searched_for_outer_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    let sql = "SELECT * FROM (VALUES (4), (5)) v (x) JOIN tree ON tree.id = v.x";
    assert_rows(
        &mut s,
        &format!("EXPLAIN (COSTS OFF) {sql}"),
        &[
            "Nested Loop",
            "->  Values Scan on",
            "->  Append",
            "->  Index Scan using tree_pkey on tree tree_1",
            "Index Cond: (id = ",
            "->  Index Scan using leaf_pkey on leaf tree_2",
            "Index Cond: (id = ",
        ],
    );
    assert_rows(&mut s, sql, &["r", "l"]);
}

#[test]
fn sorted_set_operations_compare_neighbours() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    tables(&mut s);
    s.simple_query("SET enable_hashagg = off").unwrap();
    let both = "SELECT a FROM inc INTERSECT ALL SELECT id FROM tree";
    assert_rows(
        &mut s,
        &format!("EXPLAIN (COSTS OFF) {both}"),
        &[
            "SetOp Intersect All",
            "->  Index Only Scan using inc_a on inc",
            "->  Merge Append",
            "Sort Key: tree.id",
            "->  Index Only Scan using tree_pkey on tree tree_1",
            "->  Index Only Scan using leaf_pkey on leaf tree_2",
        ],
    );
    assert_rows(&mut s, &format!("SELECT count(*) FROM ({both}) s"), &["50"]);
    assert_rows(&mut s, "SELECT count(*) FROM (SELECT a FROM inc EXCEPT ALL SELECT id FROM tree) s", &["4950"]);
    assert_rows(&mut s, "SELECT count(*) FROM (SELECT a FROM inc EXCEPT SELECT id FROM tree) s", &["1"]);
    // A constant in one input is not the value of every row.
    assert_rows(&mut s, "SELECT 'test' AS c UNION SELECT 'a' UNION SELECT 'z' ORDER BY 1", &["a", "test", "z"]);
}

#[test]
fn a_boolean_column_without_statistics_is_true_in_half_of_the_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE flags (f bool, n int)").unwrap();
    s.simple_query("INSERT INTO flags SELECT g % 2 = 0, g FROM generate_series(1, 1000) g").unwrap();
    for (test, count) in [("f", "rows=1235"), ("NOT f", "rows=1235"), ("f IS UNKNOWN", "rows=12 "), ("f IS NOT UNKNOWN", "rows=2458")] {
        assert_rows(&mut s, &format!("EXPLAIN SELECT * FROM flags WHERE {test}"), &[count, "Filter: "]);
    }
}

#[test]
fn an_outer_join_stays_above_a_filter_on_what_a_lower_one_nulls() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE big (f1 int, f2 text)",
        "CREATE TABLE few (f1 int)",
        "INSERT INTO big SELECT x, repeat('xyzzy', 100) FROM generate_series(1, 10000) x",
        "INSERT INTO few VALUES (0), (1), (9999)",
        "ANALYZE big",
        "ANALYZE few",
    ] {
        s.simple_query(sql).unwrap();
    }
    let inner = "SELECT b.f1 FROM big b LEFT JOIN big c ON b.f1 = c.f1 WHERE COALESCE(c.f1, 0) = 0";
    let sql = format!("SELECT a.f1 FROM few a LEFT JOIN ({inner}) d ON a.f1 = d.f1 WHERE COALESCE(d.f1, 0) = 0 ORDER BY 1");
    assert_rows(&mut s, &sql, &["0", "1", "9999"]);
}

#[test]
fn a_condition_that_tells_equal_values_apart_waits_for_the_grouping() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TYPE num AS (x numeric)",
        "CREATE TABLE n1 (a num)",
        "CREATE TABLE n2 (a num)",
        "INSERT INTO n1 VALUES (ROW(1.00))",
        "INSERT INTO n2 VALUES (ROW(1.0))",
        "CREATE COLLATION loose (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        "CREATE TABLE names (n text COLLATE loose, k int)",
        "INSERT INTO names VALUES ('abc', 1), ('ABC', 2)",
    ] {
        s.simple_query(sql).unwrap();
    }
    // Both numbers are equal, and the value of the first input is kept. `*=` compares how they are stored.
    for (op, condition, count) in [
        ("INTERSECT", "a *= ROW(1.0)::num", "0"),
        ("INTERSECT", "a *= ROW(1.00)::num", "1"),
        ("INTERSECT", "a = ROW(1.0)::num", "1"),
        ("UNION ALL", "a *= ROW(1.0)::num", "1"),
    ] {
        let sql = format!("SELECT count(*) FROM (SELECT a FROM n1 {op} SELECT a FROM n2) s WHERE {condition}");
        assert_rows(&mut s, &sql, &[count]);
    }
    let first = "SELECT n FROM (SELECT DISTINCT ON (n) n, k FROM names ORDER BY n, k) s";
    assert_rows(&mut s, &format!("{first} WHERE n = 'ABC' COLLATE \"C\""), &[]);
    assert_rows(&mut s, &format!("{first} WHERE n = 'ABC'"), &["abc"]);
}

#[test]
fn an_append_keeps_the_names_of_each_input() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE w1 (a text, b text)",
        "CREATE TABLE w2 (ab text PRIMARY KEY)",
        "INSERT INTO w1 VALUES ('a', 'b'), ('x', 'y')",
        "INSERT INTO w2 VALUES ('ab'), ('xy')",
    ] {
        s.simple_query(sql).unwrap();
    }
    let union = "SELECT * FROM (SELECT a || b AS ab FROM w1 UNION ALL SELECT * FROM w2) t";
    assert_rows(
        &mut s,
        &format!("EXPLAIN (COSTS OFF) {union} WHERE ab = 'ab'"),
        &[
            "Append",
            "->  Seq Scan on w1",
            "Filter: ((a || b) = 'ab'::text)",
            "->  Index Only Scan using w2_pkey on w2",
            "Index Cond: (ab = 'ab'::text)",
        ],
    );
    assert_rows(&mut s, &format!("{union} WHERE ab = 'ab'"), &["ab", "ab"]);
    assert_rows(&mut s, &format!("{union} ORDER BY 1 LIMIT 3"), &["ab", "ab", "xy"]);
    let alone = "SELECT * FROM (SELECT a || b AS ab FROM w1 WHERE false UNION ALL SELECT * FROM w2) t ORDER BY ab";
    assert_rows(&mut s, alone, &["ab", "xy"]);
    assert_lines_in_plan(&mut s, alone, "on w2");
    // The keys to merge by can read the row of an outer query.
    let merged = "SELECT ARRAY(SELECT f.i FROM ((SELECT d + g.i FROM generate_series(4, 30, 3) d ORDER BY 1) UNION ALL \
                  (SELECT d + g.i FROM generate_series(0, 30, 5) d ORDER BY 1)) f(i) ORDER BY f.i LIMIT 10)::text \
                  FROM generate_series(1, 3) g(i)";
    let expected = ["{1,5,6,8,11,11,14,16,17,20}", "{2,6,7,9,12,12,15,17,18,21}", "{3,7,8,10,13,13,16,18,19,22}"];
    assert_rows(&mut s, merged, &expected);
    assert_lines_in_plan(&mut s, merged, "Merge Append");
}
