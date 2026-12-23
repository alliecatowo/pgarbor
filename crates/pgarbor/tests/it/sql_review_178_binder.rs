//! Binder paths of the SQL surface that the recorded cases do not reach. Expected results are
//! PostgreSQL 18.6's.
use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

#[test]
fn an_untyped_empty_array_is_located_when_a_cast_encloses_its_call() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for (sql, position) in [
        ("SELECT cardinality(ARRAY[])::int", 20),
        ("SELECT cardinality((ARRAY[]))::int", 21),
        ("SELECT (cardinality(ARRAY[]))::int", 21),
        ("SELECT CAST(cardinality(ARRAY[]) AS int)", 25),
        ("SELECT (ARRAY[])::int[], cardinality(ARRAY[])::int", 38),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.position), ("42P18", Some(position)), "{sql}");
    }
}

#[test]
fn a_comment_ends_the_operator_of_a_quantified_sub_query() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "SELECT 'abc' ~/* comment */ ANY (SELECT 'a')",
        "SELECT 'abc' ~-- comment\n ANY (SELECT 'a')",
        "SELECT 1 </* c */ ANY (SELECT 2)",
        "SELECT 1 <=/**/ALL (SELECT 2)",
        "SELECT 1 <>--\nALL (SELECT 2)",
    ] {
        assert_eq!(rows(&mut s, sql), [[Datum::Bool(true)]], "{sql}");
    }
}

#[test]
fn a_sql_function_that_is_not_inlined_keeps_its_declared_volatility() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for (n, body) in [
        "SELECT DISTINCT 1",
        "SELECT 1 GROUP BY 1",
        "SELECT 1 GROUP BY ()",
        "SELECT 1 GROUP BY GROUPING SETS (())",
        "SELECT 1 AS x WINDOW w AS (ORDER BY 1)",
    ]
    .into_iter()
    .enumerate()
    {
        execute(&mut s, &format!("CREATE FUNCTION f{n}() RETURNS int LANGUAGE sql AS '{body}'"));
        let sql = format!("CREATE TABLE t{n} (a int, b int GENERATED ALWAYS AS (f{n}()) STORED)");
        let error = s.simple_query(&sql).expect_err(body);
        assert_eq!(
            (error.sqlstate.code(), error.message.as_str()),
            ("42P17", "generation expression is not immutable"),
            "{body}"
        );
    }
    execute(&mut s, "CREATE FUNCTION plain() RETURNS int LANGUAGE sql AS 'SELECT 1'");
    execute(&mut s, "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (plain()) STORED)");
}

// PG builds SEARCH and CYCLE from the built-in functions themselves, not from their names.
#[test]
fn search_and_cycle_ignore_functions_and_types_that_shadow_the_built_ins() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE SCHEMA mine",
        "SET search_path = mine, pg_catalog",
        "CREATE FUNCTION array_cat(anycompatiblearray, anycompatiblearray) RETURNS anycompatiblearray LANGUAGE sql AS 'SELECT $1'",
        "CREATE FUNCTION split_part(text, text, int) RETURNS text LANGUAGE sql AS $$SELECT '0'$$",
        "CREATE FUNCTION ltrim(text, text) RETURNS text LANGUAGE sql AS $$SELECT '0'$$",
        "CREATE DOMAIN int8 AS pg_catalog.text",
        "CREATE TABLE e(a int, b int)",
        "INSERT INTO e VALUES (1, 2), (2, 3), (3, 2)",
    ] {
        execute(&mut s, sql);
    }
    // LIMIT: a traversal that misses its cycle would not end.
    let walk = |clauses: &str, columns: &str| {
        format!(
            "WITH RECURSIVE w(a, b) AS (SELECT * FROM e WHERE a = 1 UNION ALL \
             SELECT e.* FROM e, w WHERE e.a = w.b) {clauses} CYCLE a SET m USING p \
             SELECT {columns} FROM w LIMIT 10"
        )
    };
    let depth = walk("SEARCH DEPTH FIRST BY a SET o", "o::pg_catalog.text, m, p::pg_catalog.text");
    let expected = [("{(1)}", false), ("{(1),(2)}", false), ("{(1),(2),(3)}", false), ("{(1),(2),(3),(2)}", true)];
    let expected: Vec<Vec<Datum>> = expected
        .iter()
        .map(|(path, cycle)| vec![Datum::Text((*path).into()), Datum::Bool(*cycle), Datum::Text((*path).into())])
        .collect();
    assert_eq!(rows(&mut s, &depth), expected);
    let breadth = walk("SEARCH BREADTH FIRST BY a SET o", "o::pg_catalog.text");
    let expected: Vec<Vec<Datum>> =
        ["(0,1)", "(1,2)", "(2,3)", "(3,2)"].iter().map(|o| vec![Datum::Text((*o).into())]).collect();
    assert_eq!(rows(&mut s, &breadth), expected);
}

#[test]
fn a_stored_definition_keeps_the_operator_of_its_quantified_sub_query() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(x text)",
        "INSERT INTO t VALUES ('a'), ('b')",
        "CREATE VIEW v AS SELECT x FROM t WHERE x ~<~ ANY (SELECT 'b') AND x ~<=~ ALL ((SELECT 'b'))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t USING (x OPERATOR(pg_catalog.~<~) ANY (VALUES ('b')))",
        "GRANT SELECT ON t TO u",
    ] {
        execute(&mut s, sql);
    }
    let a = [[Datum::Text("a".into())]];
    assert_eq!(rows(&mut s, "SELECT * FROM v"), a);
    // An array that begins with a sub-query is not a quantified sub-query.
    assert_eq!(rows(&mut s, "SELECT 'a' ~<~ ANY ((SELECT ARRAY['b']) || (SELECT ARRAY['a']))"), [[Datum::Bool(true)]]);
    execute(&mut s, "SET ROLE u");
    assert_eq!(rows(&mut s, "SELECT * FROM t"), a);
}

// Binding a body that defines a generated column would check the same call again, without end. PG
// analyzes only the body's query, so such a function keeps its declared volatility.
#[test]
fn a_sql_function_with_a_ddl_body_is_not_analyzed_for_inlining() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SET check_function_bodies = off");
    for (n, body) in [
        "CREATE TABLE inner_t (x int GENERATED ALWAYS AS (f0()) STORED)",
        "CREATE TABLE inner_t (a int, x int GENERATED ALWAYS AS (f1()) STORED)",
    ]
    .into_iter()
    .enumerate()
    {
        execute(&mut s, &format!("CREATE FUNCTION f{n}() RETURNS int LANGUAGE sql AS '{body}'"));
        let sql = format!("CREATE TABLE t (g int GENERATED ALWAYS AS (f{n}()) STORED)");
        let error = s.simple_query(&sql).expect_err(body);
        assert_eq!(
            (error.sqlstate.code(), error.message.as_str()),
            ("42P17", "generation expression is not immutable"),
            "{body}"
        );
    }
}

// PG compares a row with the CYCLE path by the built-in record equality, not by the name `=`.
#[test]
fn cycle_ignores_a_record_equality_operator_that_shadows_the_built_in() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE SCHEMA mine",
        "CREATE FUNCTION mine.never(record, record) RETURNS bool LANGUAGE plpgsql AS 'BEGIN RETURN false; END'",
        "CREATE OPERATOR mine.= (FUNCTION = mine.never, LEFTARG = record, RIGHTARG = record)",
        "SET search_path = mine, pg_catalog",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT ROW(1) = ANY(ARRAY[ROW(1)])"), [[Datum::Bool(false)]]);
    // LIMIT: a traversal that misses its cycle would not end.
    let walk = "WITH RECURSIVE t(a) AS (SELECT 1 UNION ALL SELECT 3 - a FROM t) CYCLE a SET m USING p \
                SELECT a, m, p::pg_catalog.text FROM t LIMIT 10";
    let expected: Vec<Vec<Datum>> = [(1, false, "{(1)}"), (2, false, "{(1),(2)}"), (1, true, "{(1),(2),(1)}")]
        .iter()
        .map(|(a, m, p)| vec![Datum::Int4(*a), Datum::Bool(*m), Datum::Text((*p).into())])
        .collect();
    assert_eq!(rows(&mut s, walk), expected);
}

#[test]
fn search_and_cycle_find_the_self_reference_inside_a_parenthesized_join() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for from in [
        "(t CROSS JOIN (VALUES (1)) AS v(x)) WHERE t.n < 3",
        "((t CROSS JOIN (VALUES (1)) AS v(x)) CROSS JOIN (VALUES (2)) AS w(y)) WHERE t.n < 3",
        "((t CROSS JOIN (VALUES (1)) AS v(x)) AS i CROSS JOIN (VALUES (2)) AS w(y)) AS j WHERE j.n < 3",
    ] {
        let target = if from.ends_with("j.n < 3") { "j.n" } else { "t.n" };
        for clause in ["SEARCH DEPTH FIRST BY n SET o", "CYCLE n SET c USING p"] {
            let sql = format!(
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT {target} + 1 FROM {from}) {clause} \
                 SELECT n FROM t ORDER BY n"
            );
            assert_eq!(rows(&mut s, &sql), [[Datum::Int4(1)], [Datum::Int4(2)], [Datum::Int4(3)]], "{sql}");
        }
    }
    // A sub-query is a query level of its own.
    let error = s
        .simple_query(
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT q.n + 1 FROM (SELECT * FROM t) AS q WHERE q.n < 3) \
             SEARCH DEPTH FIRST BY n SET o SELECT n FROM t",
        )
        .expect_err("self reference in a sub-query");
    assert_eq!(error.sqlstate.code(), "0A000");
}

#[test]
fn search_and_cycle_columns_are_not_distinct_keys_of_the_recursive_term() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for clause in ["SEARCH DEPTH FIRST BY n SET o", "SEARCH BREADTH FIRST BY n SET o", "CYCLE n SET c USING p"] {
        for select in ["DISTINCT 3", "DISTINCT ON (1) 3", "ALL 3"] {
            let sql = format!(
                "WITH RECURSIVE t(n) AS (SELECT n FROM (VALUES (1), (2)) AS seed(n) \
                 UNION ALL SELECT {select} FROM t WHERE n < 3) {clause} SELECT count(*) FROM t WHERE n = 3"
            );
            let expected = if select == "ALL 3" { 2 } else { 1 };
            assert_eq!(rows(&mut s, &sql), [[Datum::Int8(expected)]], "{sql}");
        }
    }
}

#[test]
fn a_view_depends_on_the_types_of_its_column_definitions() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for (n, from) in [
        "json_to_record('{}') AS r(x d0)",
        "ROWS FROM (json_to_record('{}') AS (x d1[]), generate_series(1, 2)) r",
        "JSON_TABLE('{}'::jsonb, '$' COLUMNS (x d2)) r",
    ]
    .iter()
    .enumerate()
    {
        execute(&mut s, &format!("CREATE DOMAIN d{n} AS text"));
        execute(&mut s, &format!("CREATE VIEW v{n} AS SELECT 1 AS one FROM {from}"));
        let error = s.simple_query(&format!("DROP DOMAIN d{n}")).expect_err(from);
        assert_eq!(error.sqlstate.code(), "2BP01", "{from}");
        execute(&mut s, &format!("DROP DOMAIN d{n} CASCADE"));
        let error = s.simple_query(&format!("SELECT * FROM v{n}")).expect_err(from);
        assert_eq!(error.sqlstate.code(), "42P01", "{from}");
    }
}

// The names the rewrite passes the previous row's values under are its own.
#[test]
fn search_and_cycle_hidden_columns_do_not_collide_with_other_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let text = |v: &str| Datum::Text(v.into());
    for (clause, expected) in [
        ("SEARCH DEPTH FIRST BY n SET seq", ["{(1)}", "{(1),(2)}", "{(1),(2),(3)}"]),
        ("SEARCH BREADTH FIRST BY n SET seq", ["(0,1)", "(1,2)", "(2,3)"]),
        ("CYCLE n SET c USING seq", ["{(1)}", "{(1),(2)}", "{(1),(2),(3)}"]),
    ] {
        let sql = format!(
            "WITH RECURSIVE t(n, \"*previous seq*\") AS (SELECT 1, 'a'::text UNION ALL \
             SELECT n + 1, \"*previous seq*\" || 'b' FROM t WHERE n < 3) {clause} \
             SELECT \"*previous seq*\", seq::text AS s FROM t ORDER BY n"
        );
        let expected: Vec<Vec<Datum>> =
            ["a", "ab", "abb"].iter().zip(expected).map(|(a, b)| vec![text(a), text(b)]).collect();
        assert_eq!(rows(&mut s, &sql), expected, "{sql}");
    }
    // A column named like the stand-in for a repeated one.
    let repeated = "WITH RECURSIVE t(a, a, \"*column 0*\") AS (SELECT 1, 2, 3 UNION ALL \
                    SELECT 1, 2, \"*column 0*\" + 1 FROM t WHERE \"*column 0*\" < 5) \
                    SEARCH DEPTH FIRST BY \"*column 0*\" SET o SELECT o::text AS s FROM t ORDER BY o";
    let expected: Vec<Vec<Datum>> =
        ["{(3)}", "{(3),(4)}", "{(3),(4),(5)}"].iter().map(|o| vec![text(o)]).collect();
    assert_eq!(rows(&mut s, repeated), expected);
    // Names of 63 bytes that differ in the last one.
    let long = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) \
                CYCLE n SET mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmma USING mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmb SELECT mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmb::text AS p FROM t ORDER BY n";
    let expected: Vec<Vec<Datum>> = ["{(1)}", "{(1),(2)}", "{(1),(2),(3)}"].iter().map(|p| vec![text(p)]).collect();
    assert_eq!(rows(&mut s, long), expected);
}
