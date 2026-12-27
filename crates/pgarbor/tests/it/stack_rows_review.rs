//! Review findings of the stack that changed which rows or values came back (PostgreSQL 18.6).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn int8s(rows: &[[i64; 2]]) -> Vec<Vec<Datum>> {
    rows.iter().map(|r| r.iter().map(|v| Datum::Int8(*v)).collect()).collect()
}

#[test]
fn sort_keys_written_alike_keep_their_own_values() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int4)");
    execute(&mut s, "INSERT INTO g VALUES (1), (2)");
    execute(&mut s, "CREATE SEQUENCE n");
    execute(&mut s, "CREATE SEQUENCE other");
    let got = rows(&mut s, "SELECT k, l FROM (SELECT nextval('n') k, nextval('n') l, nextval('other') m FROM g ORDER BY 1, 2 OFFSET 0) q");
    assert_eq!(got, int8s(&[[1, 2], [3, 4]]));
    assert_eq!(rows(&mut s, "SELECT last_value, currval('n') FROM other"), int8s(&[[2, 4]]));
    // A column computed after the sort, and keys named in the other order (PostgreSQL 18.6).
    let got = rows(&mut s, "SELECT k, l FROM (SELECT nextval('n') k, nextval('n') l, nextval('other') m FROM g ORDER BY 2, 1 OFFSET 0) q");
    assert_eq!(got, int8s(&[[5, 6], [7, 8]]));
}

#[test]
fn a_unique_index_under_another_equality_does_not_make_a_join_unique() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (name, body) in [
        ("s_lt", "$1 < $2 or ($1 = $2 and scale($1) < scale($2))"),
        ("s_le", "$1 < $2 or ($1 = $2 and scale($1) <= scale($2))"),
        ("s_eq", "$1 = $2 and scale($1) = scale($2)"),
        ("s_ge", "$1 > $2 or ($1 = $2 and scale($1) >= scale($2))"),
        ("s_gt", "$1 > $2 or ($1 = $2 and scale($1) > scale($2))"),
    ] {
        execute(&mut s, &format!("CREATE FUNCTION {name}(numeric, numeric) RETURNS bool LANGUAGE sql IMMUTABLE AS 'select {body}'"));
    }
    execute(&mut s, "CREATE FUNCTION s_cmp(numeric, numeric) RETURNS int LANGUAGE sql IMMUTABLE AS 'select case when $1 < $2 then -1 when $1 > $2 then 1 else sign(scale($1) - scale($2))::int end'");
    for (op, name) in [("<<<", "s_lt"), ("<<=", "s_le"), ("===", "s_eq"), (">>=", "s_ge"), (">>>", "s_gt")] {
        execute(&mut s, &format!("CREATE OPERATOR {op} (leftarg = numeric, rightarg = numeric, function = {name})"));
    }
    execute(&mut s, "CREATE OPERATOR CLASS s_ops FOR TYPE numeric USING btree AS OPERATOR 1 <<<, OPERATOR 2 <<=, OPERATOR 3 ===, OPERATOR 4 >>=, OPERATOR 5 >>>, FUNCTION 1 s_cmp(numeric, numeric)");
    execute(&mut s, "CREATE TABLE l (x numeric)");
    execute(&mut s, "CREATE TABLE r (y numeric)");
    execute(&mut s, "CREATE UNIQUE INDEX ON r (y s_ops)");
    execute(&mut s, "INSERT INTO l VALUES (1)");
    execute(&mut s, "INSERT INTO r VALUES (1.0), (1.00)");
    // `=` matches both rows of `r`.
    for sql in [
        "SELECT count(*) FROM (SELECT l.x FROM l LEFT JOIN r ON r.y = l.x) q",
        "SELECT count(*) FROM (SELECT l.x FROM l LEFT JOIN r ON r.y = 1) q",
        "SELECT count(*) FROM l JOIN r ON r.y = l.x",
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(2)]], "{sql}");
    }
}

#[test]
fn a_filter_under_another_collation_does_not_restrict_the_inputs_of_a_full_join() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    execute(&mut s, "CREATE TABLE a (t text COLLATE \"C\")");
    execute(&mut s, "CREATE TABLE b (t text COLLATE \"C\")");
    execute(&mut s, "CREATE TABLE c (t text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO a VALUES ('A')");
    execute(&mut s, "INSERT INTO b VALUES ('a')");
    execute(&mut s, "INSERT INTO c VALUES ('A')");
    // `c.t = 'A'` brings in a class under the collation of the join.
    let got = rows(
        &mut s,
        "SELECT a.t, b.t FROM a FULL JOIN b ON a.t = b.t CROSS JOIN c \
         WHERE COALESCE(a.t, b.t) = 'a' COLLATE ci AND c.t = 'A' ORDER BY 1, 2",
    );
    let want = vec![vec![Datum::Text("A".into()), Datum::Null], vec![Datum::Null, Datum::Text("a".into())]];
    assert_eq!(got, want);
}

#[test]
fn in_runs_the_volatile_sort_of_its_subquery_once() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE su (x int4)");
    execute(&mut s, "CREATE TABLE tt (x int4)");
    execute(&mut s, "INSERT INTO su VALUES (1), (2)");
    execute(&mut s, "INSERT INTO tt VALUES (1), (2), (3), (4)");
    execute(&mut s, "CREATE SEQUENCE s");
    let got = rows(&mut s, "SELECT x FROM tt WHERE tt.x IN (SELECT su.x FROM su ORDER BY nextval('s')) ORDER BY x");
    assert_eq!(got, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "SELECT last_value FROM s"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn the_whole_row_of_an_unmatched_join_alias_is_null() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for join in ["CROSS JOIN", "FULL JOIN", "LEFT JOIN"] {
        let on = if join == "CROSS JOIN" { "" } else { " ON true" };
        let sql = format!(
            "SELECT to_jsonb(j) IS NULL FROM (VALUES (0), (1)) AS l(x) \
             LEFT JOIN ((VALUES (1)) AS a(y) {join} (VALUES (2)) AS b(z){on}) AS j ON l.x = 1 ORDER BY l.x"
        );
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Bool(true)], vec![Datum::Bool(false)]], "{join}");
    }
    // A matched row of NULL columns is not NULL.
    let sql = "SELECT to_jsonb(j) IS NULL FROM (VALUES (0)) AS l(x) \
               LEFT JOIN ((VALUES (NULL::int4)) AS a(y) CROSS JOIN (VALUES (NULL::int4)) AS b(z)) AS j ON true";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(false)]]);
    let sql = "SELECT to_jsonb(j) IS NULL FROM ((VALUES (1)) AS a(y) CROSS JOIN (VALUES (2)) AS b(z)) AS j \
               RIGHT JOIN (VALUES (0)) AS l(x) ON false";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_condition_that_reads_no_relation_of_a_join_still_filters_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int4)");
    execute(&mut s, "CREATE TABLE t (x int4)");
    execute(&mut s, "INSERT INTO b VALUES (1)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    let got = rows(&mut s, "SELECT (SELECT count(*) FROM b b1, b b2 WHERE t.x = 1) FROM t ORDER BY x");
    assert_eq!(got, vec![vec![Datum::Int8(1)], vec![Datum::Int8(0)]]);
    execute(&mut s, "CREATE FUNCTION f(admin bool) RETURNS int8 LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT count(*) FROM b b1, b b2 WHERE admin = true); END'");
    assert_eq!(rows(&mut s, "SELECT f(false), f(true)"), vec![vec![Datum::Int8(0), Datum::Int8(1)]]);
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "GRANT SELECT ON b TO reader");
    execute(&mut s, "ALTER TABLE b ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY p ON b USING (current_setting('app.admin', true) = 'on')");
    execute(&mut s, "SET ROLE reader");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM b b1, b b2"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn in_over_a_volatile_sort_does_not_run_it_for_each_outer_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE su (x int4, y int4)");
    execute(&mut s, "CREATE TABLE tt (x int8, y int4)");
    execute(&mut s, "INSERT INTO su VALUES (1, 1), (2, 2)");
    execute(&mut s, "INSERT INTO tt VALUES (1, 1), (2, 2), (3, 3), (4, 4)");
    execute(&mut s, "CREATE SEQUENCE s");
    // A test that no hash table answers: PostgreSQL still reads the sub-query once, so at most one value per row of it.
    for test in ["x IN (SELECT su.x", "(y, y) IN (SELECT su.x, su.y"] {
        execute(&mut s, "SELECT setval('s', 1, false)");
        let got = rows(&mut s, &format!("SELECT count(*) FROM tt WHERE {test} FROM su ORDER BY nextval('s'))"));
        assert_eq!(got, vec![vec![Datum::Int8(2)]], "{test}");
        assert!(matches!(rows(&mut s, "SELECT last_value FROM s")[0][0], Datum::Int8(v) if v <= 2), "{test}");
    }
}
