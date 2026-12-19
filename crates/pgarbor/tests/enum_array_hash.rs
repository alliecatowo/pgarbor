//! `hash_array` over enum (and domain) arrays, and PostgreSQL's operator rules for domains over enums.
mod support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup(s: &mut Session) {
    execute(s, "CREATE TYPE color AS ENUM ('red', 'purple')");
    execute(s, "CREATE DOMAIN shade AS color");
    execute(s, "CREATE DOMAIN tint AS shade");
    execute(s, "CREATE TABLE t(id int primary key, a color[], b tint[])");
    execute(s, "INSERT INTO t VALUES (1, '{red,purple,NULL}', '{red,purple,NULL}')");
}

fn int4(s: &mut Session, sql: &str) -> i32 {
    match rows(s, sql)[0][0] {
        Datum::Int4(v) => v,
        ref other => panic!("expected int4 from {sql}: {other:?}"),
    }
}

fn int8(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql)[0][0] {
        Datum::Int8(v) => v,
        ref other => panic!("expected int8 from {sql}: {other:?}"),
    }
}

/// `(hash_array(a), hash_array(b), hash_array_extended(a, 7))`.
fn hashes(s: &mut Session) -> (i32, i32, i64) {
    (
        int4(s, "SELECT hash_array(a) FROM t"),
        int4(s, "SELECT hash_array(b) FROM t"),
        int8(s, "SELECT hash_array_extended(a, 7) FROM t"),
    )
}

#[test]
fn enum_array_hash_combines_element_hashes_and_survives_rename() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup(&mut s);

    let fold = |h: i32, e: i32| h.wrapping_mul(31).wrapping_add(e);
    let red = int4(&mut s, "SELECT hashenum('red'::color)");
    let purple = int4(&mut s, "SELECT hashenum('purple'::color)");
    let expected = fold(fold(fold(1, red), purple), 0);
    let red7 = int8(&mut s, "SELECT hashenumextended('red'::color, 7)");
    let purple7 = int8(&mut s, "SELECT hashenumextended('purple'::color, 7)");
    let expected7 = [red7, purple7, 0].iter().fold(1i64, |h, &e| h.wrapping_mul(31).wrapping_add(e));

    let before = hashes(&mut s);
    assert_eq!(before, (expected, expected, expected7));

    execute(&mut s, "ALTER TYPE color RENAME VALUE 'purple' TO 'mauve'");
    assert_eq!(hashes(&mut s), before);
    assert_eq!(int4(&mut s, "SELECT hash_array('{red,mauve,NULL}'::color[])"), expected);
}

#[test]
fn domain_elements_hash_like_their_base_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN positive AS int");
    assert_eq!(
        int4(&mut s, "SELECT hash_array('{1,2}'::positive[])"),
        int4(&mut s, "SELECT hash_array('{1,2}'::int[])")
    );
}

/// PostgreSQL 18 resolves no comparison operator for a domain over an enum: the polymorphic enum
/// operators do not accept the domain, so callers must cast to the base type.
#[test]
fn domain_over_enum_comparison_needs_a_cast_to_the_base_enum() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE color AS ENUM ('red', 'mauve')");
    execute(&mut s, "CREATE DOMAIN shade AS color");
    execute(&mut s, "CREATE TABLE t(id int primary key, d shade)");
    execute(&mut s, "INSERT INTO t VALUES (1, 'red'), (2, 'mauve')");

    let err = s.simple_query("SELECT id FROM t WHERE d = 'mauve'").unwrap_err();
    assert_eq!(err.sqlstate.to_string(), "42883", "{err:?}");
    assert_eq!(err.message, "operator does not exist: shade = unknown");
    assert_eq!(rows(&mut s, "SELECT id FROM t WHERE d::color = 'mauve'"), vec![vec![Datum::Int4(2)]]);
}
