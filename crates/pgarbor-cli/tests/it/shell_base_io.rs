//! A base type over a builtin's I/O has that builtin's values, so an internal function declared over
//! it runs the builtin on them (PG calls the C symbol without checking the declared types).
use crate::support;
use serde_json::json;
use support::*;

#[test]
fn internal_function_over_a_base_type_with_builtin_io_runs_the_builtin() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TYPE mybool"));
    json_ok(c.sql("main", "CREATE FUNCTION mybool_in(cstring) RETURNS mybool AS 'boolin' LANGUAGE internal IMMUTABLE STRICT"));
    json_ok(c.sql("main", "CREATE FUNCTION mybool_out(mybool) RETURNS cstring AS 'boolout' LANGUAGE internal IMMUTABLE STRICT"));
    json_ok(c.sql("main", "CREATE TYPE mybool (INPUT = mybool_in, OUTPUT = mybool_out, INTERNALLENGTH = 1, PASSEDBYVALUE, ALIGNMENT = char)"));
    assert_eq!(c.rows("main", "SELECT mybool_out(mybool_in('f')), mybool_in('t')::text"), json!([["f", "t"]]));
}
