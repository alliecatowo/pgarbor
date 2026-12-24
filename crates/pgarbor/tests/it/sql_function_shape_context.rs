//! Where a SQL function whose body does not give its row type is reported (expected values from
//! PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, session};

#[test]
fn row_shape_mismatch_names_where_the_body_was_checked() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE ct AS (a int, b text)");
    execute(s, "SET check_function_bodies = off");
    execute(s, "CREATE FUNCTION h() RETURNS ct LANGUAGE sql AS 'select 1'");
    execute(s, "CREATE FUNCTION h10() RETURNS ct LANGUAGE sql AS 'select 1 from (values(1)) v'");
    for (call, context) in [
        ("SELECT h()", "SQL function \"h\" during inlining"),
        ("SELECT h10()", "SQL function \"h10\" statement 1"),
    ] {
        let error = s.simple_query(call).unwrap_err();
        assert_eq!(error.message, "return type mismatch in function declared to return ct");
        assert_eq!(error.context.as_deref(), Some(context));
    }
}
