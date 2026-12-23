//! SQL/JSON behavior the recorded cases do not cover: stored expressions are deparsed and parsed
//! again, so views and constraints must survive the round trip.
use crate::support;
use serde_json::json;
use support::*;

#[test]
fn views_over_query_functions_and_json_table_survive_reopening() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(id int, j jsonb); INSERT INTO t VALUES (1, '{\"a\": 2}')"));
    json_ok(c.sql(
        "main",
        "CREATE VIEW v AS SELECT json_value(j, '$.zz' RETURNING int DEFAULT 5 ON EMPTY) AS d, \
         json_exists(j, '$.a ? (@ > $x)' PASSING 1 AS x) AS e, j IS NOT JSON ARRAY AS n, \
         json_array(id, j) AS arr, json_object('k' : id ABSENT ON NULL) AS o FROM t",
    ));
    json_ok(c.sql(
        "main",
        "CREATE VIEW w AS SELECT x.* FROM t, json_table(t.j, '$' PASSING 1 AS p COLUMNS \
         (n FOR ORDINALITY, a int PATH '$.a', NESTED PATH '$.a' COLUMNS (z text PATH '$'))) x",
    ));
    assert_eq!(
        c.rows("main", "SELECT d, e, n, arr::text, o::text FROM v"),
        json!([[5, true, true, "[1, {\"a\": 2}]", "{\"k\" : 1}"]])
    );
    assert_eq!(c.rows("main", "SELECT * FROM w"), json!([[1, 2, "2"]]));
}

#[test]
fn is_json_check_constraint_is_enforced() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(k text CHECK (k IS JSON OBJECT WITH UNIQUE KEYS))"));
    json_ok(c.sql("main", "INSERT INTO t VALUES ('{\"a\": 1}')"));
    sqlstate(c.sql("main", "INSERT INTO t VALUES ('{\"a\": 1, \"a\": 2}')"), "23514");
    sqlstate(c.sql("main", "INSERT INTO t VALUES ('[1]')"), "23514");
}

#[test]
fn empty_array_fallback_becomes_a_sql_array() {
    let c = Cli::new();
    c.init();
    assert_eq!(
        c.rows("main", "SELECT JSON_QUERY(jsonb '{}', '$.missing' RETURNING int[] EMPTY ARRAY ON EMPTY)::text"),
        json!([["{}"]])
    );
}


#[test]
fn constructor_edge_forms_bind_and_survive_reopening() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE VIEW v AS SELECT json_array('[' || '1]' FORMAT JSON)::text AS f, \
         json_array(1 RETURNING bytea)::text AS b, \
         json_array(SELECT a FROM (VALUES (ARRAY[1]), (ARRAY[2,3])) AS s(a))::text AS q",
    ));
    json_ok(c.sql(
        "main",
        "CREATE VIEW w AS SELECT * FROM json_table('[1]', '$[*]' COLUMNS (a int PATH '$')) AS json_table(x)",
    ));
    assert_eq!(c.rows("main", "SELECT * FROM v"), json!([["[[1]]", "\\x5b315d", "[[1], \n [2,3]]"]]));
    assert_eq!(c.rows("main", "SELECT x FROM w"), json!([[1]]));
    sqlstate(c.sql("main", "SELECT * FROM json_table('[]', '$' COLUMNS (x int PATH '$',)) j"), "42601");
}

#[test]
fn a_function_may_return_an_undefined_type_which_becomes_a_shell() {
    // PG: CREATE FUNCTION ... RETURNS my_str makes a shell with NOTICE `type "my_str" is not yet defined`,
    // and a later function may take that shell as an argument (NOTICE `argument type my_str is only a shell`).
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE FUNCTION my_in(cstring) RETURNS my_str AS 'textin' LANGUAGE internal IMMUTABLE STRICT"));
    json_ok(c.sql("main", "CREATE FUNCTION my_out(my_str) RETURNS cstring AS 'textout' LANGUAGE internal IMMUTABLE STRICT"));
    json_ok(c.sql("main", "CREATE FUNCTION bad_in(cstring) RETURNS no_such_type AS 'textin' LANGUAGE internal"));
    // Only an internal or C function may create a shell; for SQL the undefined name is an error.
    sqlstate(c.sql("main", "CREATE FUNCTION sql_in(cstring) RETURNS my_bad_type AS 'SELECT 1' LANGUAGE sql"), "42704");
}
