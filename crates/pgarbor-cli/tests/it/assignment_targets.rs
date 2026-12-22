//! Indirected assignment targets and inlined functions in generated columns.
use crate::support;
use serde_json::json;
use support::*;

#[test]
fn insert_into_jsonb_subscripts_and_update_through_a_nested_domain() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(j jsonb); INSERT INTO t(j['a'], j['b']['c']) VALUES ('1', '2')"));
    assert_eq!(c.rows("main", "SELECT j::text FROM t"), json!([["{\"a\": 1, \"b\": {\"c\": 2}}"]]));
    json_ok(c.sql(
        "main",
        "CREATE TYPE inner_t AS (x int, y int); CREATE DOMAIN d AS inner_t CHECK ((value).x < 10); \
         CREATE TYPE outer_t AS (i d); CREATE TABLE u(v outer_t); INSERT INTO u VALUES (ROW(ROW(1, 2)))",
    ));
    json_ok(c.sql("main", "UPDATE u SET v.i.x = 5"));
    sqlstate(c.sql("main", "UPDATE u SET v.i.x = 50"), "23514");
    assert_eq!(c.rows("main", "SELECT v::text FROM u"), json!([["(\"(5,2)\")"]]));
}

#[test]
fn generated_column_accepts_a_volatile_function_with_an_immutable_body() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql VOLATILE AS 'select $1 + 1'; \
         CREATE TABLE t(a int, b int GENERATED ALWAYS AS (f(a)) STORED); INSERT INTO t(a) VALUES (1)",
    ));
    assert_eq!(c.rows("main", "SELECT b FROM t"), json!([[2]]));
    json_ok(c.sql("main", "CREATE FUNCTION g(int) RETURNS float8 LANGUAGE sql AS 'select random() + $1'"));
    sqlstate(c.sql("main", "ALTER TABLE t ADD COLUMN r float8 GENERATED ALWAYS AS (g(a)) STORED"), "42P17");
}
