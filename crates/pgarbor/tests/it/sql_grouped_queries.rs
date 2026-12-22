//! Grouped and windowed queries that the recorded cases do not reach. Expected results are PostgreSQL
//! 18.6's.
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use crate::support::{execute, rows, seen, session};

const TABLE: &str = "CREATE TABLE t(id int, a int, b text, v numeric);
    INSERT INTO t VALUES (1,1,'x',1.5),(2,2,'y',2),(3,2,'z',null),(4,null,'x',4)";

/// The rows of `query` in its order, each as its composite text.
fn texts(s: &mut Session, query: &str) -> String {
    match rows(s, &format!("SELECT string_agg(q::text, ' ') FROM ({query}) q")).swap_remove(0).swap_remove(0) {
        Datum::Text(text) => text.to_string(),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn window_functions_read_the_rows_of_grouping_sets() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, expected) in [
        ("SELECT a, rank() OVER (ORDER BY sum(id)) FROM t GROUP BY CUBE (a) ORDER BY 1, 2", "(1,1) (2,3) (,2) (,4)"),
        ("SELECT a, sum(count(*)) OVER () FROM t GROUP BY CUBE (a) ORDER BY 1, 2", "(1,8) (2,8) (,8) (,8)"),
        ("SELECT a, lag(a) OVER (ORDER BY a) FROM t GROUP BY ROLLUP (a) ORDER BY 1, 2", "(1,) (2,1) (,2) (,)"),
        (
            "SELECT a, grouping(a), sum(sum(id)) OVER (PARTITION BY grouping(a)), count(*) OVER () \
             FROM t GROUP BY ROLLUP (a) ORDER BY 2, 1",
            "(1,0,10,4) (2,0,10,4) (,0,10,4) (,1,10,4)",
        ),
        (
            "SELECT DISTINCT grouping(a), dense_rank() OVER (ORDER BY grouping(a)) FROM t GROUP BY ROLLUP (a) ORDER BY 1",
            "(0,1) (1,2)",
        ),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
}

#[test]
fn a_sub_select_may_stand_in_an_aggregate_a_grouping_key_or_a_window_call() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    execute(&mut s, "CREATE TABLE u(id int, a int, c text); INSERT INTO u VALUES (1,1,'x'),(2,2,'q'),(3,5,'r')");
    for (query, expected) in [
        ("SELECT sum(id) FILTER (WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)) FROM t", "(6)"),
        ("SELECT sum((SELECT max(a) FROM u WHERE u.id = t.id)) FROM t", "(8)"),
        ("SELECT array_agg(id ORDER BY (SELECT -t.a), id) FROM t", "(\"{2,3,1,4}\")"),
        (
            "SELECT (SELECT t.a % 2) k, count(*) FROM t GROUP BY 1 HAVING count(*) > (SELECT 0) ORDER BY 1",
            "(0,2) (1,1) (,1)",
        ),
        ("SELECT (SELECT t.a % 2) + 1, count(*) FROM t GROUP BY (SELECT t.a % 2) ORDER BY 1", "(1,2) (2,1) (,1)"),
        (
            "SELECT (SELECT t.a % 2), count(*), grouping((SELECT t.a % 2)) FROM t GROUP BY ROLLUP (1) ORDER BY 3, 1",
            "(0,2,0) (1,1,0) (,1,0) (,4,1)",
        ),
        ("SELECT lag(a, (SELECT 2)) OVER (ORDER BY id) FROM t", "() () (1) (2)"),
        ("SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN (SELECT 1) PRECEDING AND CURRENT ROW) FROM t", "(1) (3) (5) (7)"),
        (
            "SELECT id, row_number() OVER (PARTITION BY (SELECT t.a % 2) ORDER BY (SELECT -t.id)) FROM t ORDER BY id",
            "(1,1) (2,2) (3,1) (4,1)",
        ),
        ("SELECT x.a, (SELECT count(*) FROM t GROUP BY (SELECT x.a)) FROM u x ORDER BY 1", "(1,4) (2,4) (5,4)"),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
}

#[test]
fn operators_bind_tighter_than_the_not_before_exists() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, expected) in [
        ("SELECT NOT EXISTS (SELECT 1) IS NULL", "(t)"),
        ("SELECT NOT EXISTS (SELECT 1) IS NOT NULL, NOT EXISTS (SELECT 1) = false", "(f,t)"),
        ("SELECT NOT NOT EXISTS (SELECT 1) IS NOT TRUE OR false", "(f)"),
        ("SELECT id FROM t WHERE NOT EXISTS (SELECT 1 FROM t u WHERE u.a = t.a) IN (false) ORDER BY 1", "(1) (2) (3)"),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
}

#[test]
fn a_parenthesized_list_in_group_by_is_several_keys() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, expected) in [
        ("SELECT a, count(*) FROM t GROUP BY (a, id) ORDER BY 1, 2", "(1,1) (2,1) (2,1) (,1)"),
        ("SELECT a, b, count(*) FROM t GROUP BY ((1), (2, v)) ORDER BY 1, 2", "(1,x,1) (2,y,1) (2,z,1) (,x,1)"),
        (
            "SELECT a, id, grouping(a, id, b), count(*) FROM t WHERE id < 3 GROUP BY (a, id), ROLLUP (b) ORDER BY 1, 3",
            "(1,1,0,1) (1,1,1,1) (2,2,0,1) (2,2,1,1)",
        ),
        (
            "SELECT a, b, grouping(a, id, b), count(*) FROM t WHERE id < 3 GROUP BY GROUPING SETS ((a, (id, b)), ((a, b)), ()) \
             ORDER BY 3, 1",
            "(1,x,0,1) (2,y,0,1) (1,x,2,1) (2,y,2,1) (,,7,2)",
        ),
        ("SELECT a + 1, count(*) FROM t GROUP BY ROLLUP ((a) + 1) ORDER BY 1, 2", "(2,1) (3,2) (,1) (,4)"),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
    let error = s.simple_query("SELECT a, count(*) FROM t GROUP BY ROW(a, id)").expect_err("one key");
    assert_eq!(error.sqlstate.code(), "42803");
}

#[test]
fn records_and_arrays_of_records_compare_by_their_declared_column_types() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g(s int, d int); INSERT INTO g VALUES (1, 2), (2, 1)");
    for (query, expected) in [
        (
            "WITH RECURSIVE r(n) AS (SELECT s FROM g WHERE s = 1 UNION SELECT d FROM g, r WHERE s = n) \
             CYCLE n SET c USING p SELECT * FROM r",
            "(1,f,\"{(1)}\") (2,f,\"{(1),(2)}\") (1,t,\"{(1),(2),(1)}\")",
        ),
        (
            "WITH RECURSIVE r(n, k) AS (SELECT null::int, 1 UNION ALL SELECT n, k + 1 FROM r WHERE k < 3) \
             CYCLE n SET c USING p SELECT * FROM r",
            "(,1,f,\"{()}\") (,2,t,\"{(),()}\")",
        ),
        ("SELECT row(null::int) = ANY (ARRAY[row(null::int)])", "(t)"),
        ("SELECT row(null::int, 2) = ANY (ARRAY[row(null::int, 3), row(1, 2)])", "(f)"),
        ("SELECT row(1, 2) = ANY (ARRAY[row(2)])", "(f)"),
        ("SELECT array[row(1, null::text)] UNION SELECT array[row(1, null::text)]", "(\"{\"\"(1,)\"\"}\")"),
        ("SELECT array_agg(DISTINCT ARRAY[row(s)]) FROM (SELECT s FROM g UNION ALL SELECT s FROM g) u", "(\"{{(1)},{(2)}}\")"),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
    for (query, message) in [
        ("SELECT row(null) = ANY (ARRAY[row(null)])", "could not identify an equality operator for type unknown"),
        ("SELECT row(null::json) = ANY (ARRAY[row(null::json)])", "could not identify an equality operator for type json"),
        (
            "SELECT row(null::int8) = ANY (ARRAY[row(null::int)])",
            "cannot compare dissimilar column types bigint and integer at record column 1",
        ),
        ("SELECT row(1, 2) = ANY (ARRAY[row(1)])", "cannot compare record types with different numbers of columns"),
    ] {
        assert_eq!(s.simple_query(query).expect_err(query).message, message, "{query}");
    }
}

#[test]
fn a_grouping_key_without_columns_is_null_only_as_the_grouping_target() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, expected) in [
        ("SELECT now() IS NULL, count(*) FROM t GROUP BY GROUPING SETS ((now()), ())", "(f,4) (f,4)"),
        (
            "SELECT (SELECT 1), (SELECT 1), (SELECT 1) + 1, count(*) FROM t GROUP BY GROUPING SETS ((1), ()) ORDER BY 1",
            "(1,1,2,4) (,1,2,4)",
        ),
        ("SELECT 1 + 1, 2, count(*) FROM t GROUP BY GROUPING SETS ((1 + 1), ()) ORDER BY 1", "(2,2,4) (,2,4)"),
        ("SELECT count(*) FROM t GROUP BY CUBE ((SELECT 1)) HAVING count(*) > (SELECT 1)", "(4) (4)"),
        ("SELECT (SELECT t.a) IS NULL, count(*) FROM t WHERE a = 1 GROUP BY ROLLUP ((SELECT t.a)) ORDER BY 1", "(f,1) (t,1)"),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
}

#[test]
fn grouping_in_a_window_key_names_its_own_argument() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    let query = "SELECT grouping(b), grouping(a), count(*) OVER (PARTITION BY grouping(a)), count(*) OVER (PARTITION BY grouping(b)) \
                 FROM t GROUP BY GROUPING SETS ((a), (a, b), ()) ORDER BY 2, 1";
    assert_eq!(texts(&mut s, query), "(0,0,7,4) (0,0,7,4) (0,0,7,4) (0,0,7,4) (1,0,7,4) (1,0,7,4) (1,0,7,4) (1,1,1,4)");
}

#[test]
fn a_view_keeps_grouping_and_the_form_of_its_group_by() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, group_by) in [
        ("SELECT a, GROUPING(a, b) FROM t GROUP BY ROLLUP(a, b)", "ROLLUP(a, b)"),
        ("SELECT GROUPING(b), count(*) FROM t GROUP BY a, CUBE((a, b), v), ()", "a, CUBE((a, b), v)"),
        ("SELECT GROUPING(a) FROM t GROUP BY GROUPING SETS ((a, b), a, ())", "GROUPING SETS ((a, b), (a), ())"),
        ("SELECT a FROM t GROUP BY DISTINCT ROLLUP(a, b), b", "DISTINCT ROLLUP(a, b), b"),
        ("SELECT a FROM t GROUP BY DISTINCT ROLLUP(a), a", "DISTINCT a"),
        (
            "SELECT count(*) FROM t GROUP BY GROUPING SETS (a, GROUPING SETS (b, ()), CUBE(a, (a, b)))",
            "GROUPING SETS ((a), (b), (), CUBE(a, (a, b)))",
        ),
        ("SELECT count(*) FROM t GROUP BY (), ()", "()"),
    ] {
        execute(&mut s, &format!("CREATE VIEW gv AS {query}"));
        let text = seen(&mut s, "SELECT pg_get_viewdef('gv')");
        assert!(text.ends_with(&format!("GROUP BY {group_by};")), "{text}");
        assert_eq!(rows(&mut s, "TABLE gv").len(), rows(&mut s, query).len(), "{query}");
        execute(&mut s, "DROP VIEW gv");
    }
    let query = "SELECT a, b, count(*) FROM t GROUP BY DISTINCT ROLLUP (a, b), ROLLUP (b, a) ORDER BY grouping(a, b), 1, 2";
    let expected = "(1,x,1) (2,y,1) (2,z,1) (,x,1) (1,,1) (2,,2) (,,1) (,x,2) (,y,1) (,z,1) (,,4)";
    assert_eq!(texts(&mut s, query), expected);
    let units: Vec<String> = (1..=13).map(|n| format!("a + {n}")).collect();
    let query = format!("SELECT count(*) FROM t GROUP BY GROUPING SETS (a, CUBE ({}))", units.join(", "));
    assert_eq!(seen(&mut s, &query), "54011 CUBE is limited to 12 elements");
}
