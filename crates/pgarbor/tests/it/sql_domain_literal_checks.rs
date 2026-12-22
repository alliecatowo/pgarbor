//! Domain constraints inside composite and array values: a literal of such a type is checked the way
//! PostgreSQL's input function checks it (error at the literal), and a constructed value is checked
//! without a position.
use crate::support;
use support::*;

fn error_of(s: &mut pgarbor::Session, sql: &str) -> (String, Option<u32>) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.position)
}

#[test]
fn composite_literal_reports_domain_check_at_literal() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN posint AS int CHECK (VALUE > 0)");
    execute(&mut s, "CREATE TYPE r AS (a posint, b text)");
    assert_eq!(error_of(&mut s, "SELECT '(-1,x)'::r"), ("23514".to_string(), Some(8)));
    assert_eq!(error_of(&mut s, "SELECT row(-1,'x')::r"), ("23514".to_string(), None));
    assert_eq!(error_of(&mut s, "SELECT '{\"(-1,x)\"}'::r[]"), ("23514".to_string(), Some(8)));
    execute(&mut s, "SELECT '(1,x)'::r");
}

#[test]
fn array_literal_of_domain_reports_check_at_literal() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN posint AS int CHECK (VALUE > 0)");
    assert_eq!(error_of(&mut s, "SELECT '{1,-1}'::posint[]"), ("23514".to_string(), Some(8)));
    assert_eq!(error_of(&mut s, "SELECT array[1,-1]::posint[]"), ("23514".to_string(), None));
    execute(&mut s, "SELECT '{1,2}'::posint[]");
}

#[test]
fn not_null_domain_field_rejects_null_part() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN nn AS int NOT NULL");
    execute(&mut s, "CREATE TYPE r2 AS (x nn)");
    assert_eq!(error_of(&mut s, "SELECT '()'::r2"), ("23502".to_string(), Some(8)));
}

#[test]
fn insert_of_composite_literal_checks_domain_field() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN posint AS int CHECK (VALUE > 0)");
    execute(&mut s, "CREATE TYPE r AS (a posint, b text)");
    execute(&mut s, "CREATE TABLE tt(c r)");
    assert_eq!(error_of(&mut s, "INSERT INTO tt VALUES ('(-1,x)')"), ("23514".to_string(), Some(24)));
    execute(&mut s, "INSERT INTO tt VALUES ('(1,x)')");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM tt").len(), 1);
}

#[test]
fn range_bounds_of_a_domain_subtype_are_checked() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN dsub AS int CHECK (VALUE > 0)");
    execute(&mut s, "CREATE TYPE drng AS RANGE (subtype = dsub)");
    execute(&mut s, "CREATE TABLE src(t text)");
    execute(&mut s, "INSERT INTO src VALUES ('[-7,-6)')");
    for sql in [
        "SELECT '[-5,0)'::drng",
        "SELECT '{[-5,0)}'::drng_multirange",
        "SELECT '{\"[-5,0)\"}'::drng[]",
    ] {
        assert_eq!(error_of(&mut s, sql).0, "23514", "{sql}");
    }
    assert_eq!(error_of(&mut s, "SELECT t::drng FROM src"), ("23514".to_string(), None));
    execute(&mut s, "SELECT '[1,5)'::drng");
}


#[test]
fn sql_json_functions_take_a_domain_over_json_or_jsonb() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(&mut s, "CREATE DOMAIN jd AS jsonb");
    crate::support::execute(&mut s, "CREATE DOMAIN j AS json");
    let sql = "SELECT JSON_VALUE('{\"n\":7}'::jd, '$.n') = '7' AND JSON_EXISTS('{\"n\":7}'::j, '$.n')";
    assert_eq!(crate::support::rows(&mut s, sql), vec![vec![pgarbor_types::Datum::Bool(true)]]);
}

#[test]
fn io_cast_checks_the_outer_domain_only_once() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE seq");
    execute(&mut s, "CREATE DOMAIN dr AS int4range CHECK (nextval('seq') = 1)");
    execute(&mut s, "CREATE TABLE input(v text)");
    execute(&mut s, "INSERT INTO input VALUES ('[1,3)')");
    assert_eq!(rows(&mut s, "SELECT v::dr::text FROM input"), vec![vec![pgarbor_types::Datum::text("[1,3)")]]);
    assert_eq!(rows(&mut s, "SELECT last_value FROM seq"), vec![vec![pgarbor_types::Datum::Int8(1)]]);
}
