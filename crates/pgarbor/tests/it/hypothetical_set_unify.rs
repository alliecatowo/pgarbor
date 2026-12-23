//! Hypothetical-set aggregates unify each direct argument with its ordering key (PG
//! `unify_hypothetical_args`): the key's type is preferred and both are coerced to the common type.
//! Expected messages and values are PostgreSQL 18.6's (regress `aggregates`).
use crate::support;
use pgarbor::{Database, Session};
use support::*;

#[test]
fn hypothetical_direct_argument_takes_the_key_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");

    let rank = |s: &mut Session, sql: &str| {
        let found = rows(s, sql);
        found[0][0].as_str().unwrap_or_else(|| panic!("{sql}: {found:?}")).to_string()
    };
    assert_eq!(rank(&mut s, "SELECT rank('3') WITHIN GROUP (ORDER BY x)::text FROM generate_series(1,5) x"), "3");
    assert_eq!(
        rank(&mut s, "SELECT rank('adam'::varchar) WITHIN GROUP (ORDER BY x)::text FROM (VALUES ('fred'),('jim')) v(x)"),
        "1"
    );

    let err = s
        .simple_query("SELECT rank(3) WITHIN GROUP (ORDER BY x) FROM (VALUES ('fred'),('jim')) v(x)")
        .unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("42804", "WITHIN GROUP types text and integer cannot be matched")
    );

    let err = s.simple_query("SELECT rank('fred') WITHIN GROUP (ORDER BY x) FROM generate_series(1,5) x").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("22P02", "invalid input syntax for type integer: \"fred\"")
    );
}

#[test]
fn aggregate_option_may_name_its_function_with_argument_types() {
    // PG reads only the name of `SFUNC = add_int(int8, int4)` (aggregates.sql, balk).
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION add_int(int8, int4) RETURNS int8 LANGUAGE sql AS 'SELECT $1 + $2'");
    execute(&mut s, "CREATE AGGREGATE mysum(int4) (SFUNC = add_int(int8, int4), STYPE = int8, INITCOND = '0')");
    let found = rows(&mut s, "SELECT mysum(x)::text FROM (VALUES (1),(2),(3)) v(x)");
    assert_eq!(found[0][0].as_str(), Some("6"));
}

#[test]
fn function_from_item_keeps_its_column_alias_list_in_view_text() {
    // PG always prints the complete column alias list of a function RTE (aggregates.sql, agg_view1).
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW fn_view AS SELECT i FROM generate_series(1, 3) i");
    let found = rows(&mut s, "SELECT pg_get_viewdef('fn_view'::regclass)");
    let text = found[0][0].as_str().unwrap_or_else(|| panic!("view text: {found:?}"));
    assert!(text.contains("generate_series(1, 3) i(i)"), "{text}");
}

#[test]
fn aggregate_order_by_using_names_its_nulls_placement_in_view_text() {
    // PG `get_rule_orderby`: the type's `>` prints as DESC; any other USING operator names its NULLS placement.
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW using_view AS SELECT array_agg(x ORDER BY x USING >) AS a FROM (VALUES (1),(2)) v(x)");
    let found = rows(&mut s, "SELECT pg_get_viewdef('using_view'::regclass)");
    let text = found[0][0].as_str().unwrap_or_else(|| panic!("view text: {found:?}"));
    assert!(text.contains("array_agg(x ORDER BY x DESC) AS a"), "{text}");
}
