//! A function whose return type is undefined and has a type modifier or `[]` is refused before any shell
//! type is made. The messages are PostgreSQL 18.7's (`type "x[]" does not exist`), and no shell type is left.
use serde_json::{json, Value};
use std::process::Output;
use support::*;

use crate::support;

fn first_error(output: &Output) -> Value {
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["statements"][0]["error"].clone()
}

#[test]
fn shell_return_type_with_modifier_or_array_is_refused() {
    let c = Cli::new();
    c.init();
    let typmod = c.sql(
        "main",
        "CREATE FUNCTION b2_bogus_in(cstring) RETURNS b2_bogus_shell(123) AS 'widget_in' LANGUAGE internal STRICT IMMUTABLE",
    );
    assert_eq!(first_error(&typmod)["sqlstate"], json!("42704"));
    assert_eq!(first_error(&typmod)["message"], json!("type \"b2_bogus_shell\" does not exist"));

    let array = c.sql(
        "main",
        "CREATE FUNCTION b2_bogus_in2(cstring) RETURNS b2_bogus_shell2[] AS 'widget_in' LANGUAGE internal STRICT IMMUTABLE",
    );
    assert_eq!(first_error(&array)["message"], json!("type \"b2_bogus_shell2[]\" does not exist"));

    let sql_array = c.sql("main", "CREATE FUNCTION b2_bogus_in3(cstring) RETURNS b2_bogus_shell3[] AS 'select 1' LANGUAGE sql");
    assert_eq!(first_error(&sql_array)["message"], json!("type \"b2_bogus_shell3[]\" does not exist"));

    assert_eq!(c.rows("main", "SELECT count(*) FROM pg_type WHERE typname LIKE 'b2_bogus%'"), json!([[0]]));
}
