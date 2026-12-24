//! `<@` and `@>` between an element and a range are rewritten only when they are the built-in operators. The
//! expected values were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const SETUP: &str = "
    CREATE SCHEMA my_schema;
    CREATE FUNCTION my_schema.never_contains(int4, int4range) RETURNS bool LANGUAGE sql AS 'SELECT false';
    CREATE OPERATOR my_schema.<@ (leftarg = int4, rightarg = int4range, procedure = my_schema.never_contains);
    CREATE TABLE t(a int4);
    INSERT INTO t SELECT generate_series(1, 8)";

/// The number of rows that a count query returns.
fn count(sql: &str) -> i64 {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    match rows(&mut s, sql).as_slice() {
        [row] => match row.as_slice() {
            [Datum::Int8(n)] => *n,
            other => panic!("{sql}: {other:?}"),
        },
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_user_operator_of_the_same_name_keeps_its_meaning() {
    assert_eq!(count("SELECT count(*) FROM t WHERE a OPERATOR(my_schema.<@) '[2,4]'::int4range"), 0);
}

#[test]
fn the_built_in_operators_are_rewritten_to_the_bounds() {
    assert_eq!(count("SELECT count(*) FROM t WHERE a <@ '[2,4]'::int4range"), 3);
    assert_eq!(count("SELECT count(*) FROM t WHERE '[2,4]'::int4range @> a"), 3);
}
