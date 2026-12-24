//! The whole row of a function in FROM has the function's row type (expected values from PostgreSQL 18.7).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn view_over_the_whole_row_of_a_composite_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE ct AS (a int, b text)");
    execute(s, "CREATE FUNCTION g() RETURNS ct LANGUAGE sql AS 'select 1, ''x'''");
    execute(s, "CREATE VIEW v AS SELECT q FROM g() q");
    let def = rows(s, "SELECT pg_get_viewdef('v')");
    assert_eq!(def, [[Datum::text(" SELECT q.*::ct AS q\n   FROM g() q(a, b);")]]);
    let ty = rows(s, "SELECT atttypid::regtype::text FROM pg_attribute WHERE attrelid = 'v'::regclass");
    assert_eq!(ty, [[Datum::text("ct")]]);
}

/// The stored text names the row type, so renaming the table or the type rewrites it, without making
/// the view an object that uses the type in an expression.
#[test]
fn view_over_the_whole_row_of_a_function_follows_renames() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE tt(x int)");
    execute(s, "INSERT INTO tt VALUES (1)");
    execute(s, "CREATE FUNCTION gt() RETURNS SETOF tt LANGUAGE plpgsql AS $$ BEGIN RETURN; END $$");
    execute(s, "CREATE TYPE ct AS (x int)");
    execute(s, "CREATE FUNCTION g() RETURNS ct LANGUAGE plpgsql AS $$ BEGIN RETURN row(7); END $$");
    execute(s, "CREATE VIEW w AS SELECT q FROM gt() q");
    execute(s, "CREATE VIEW v AS SELECT q FROM g() q");
    execute(s, "ALTER TABLE tt RENAME TO tt2");
    execute(s, "ALTER TYPE ct RENAME TO ct2");
    execute(s, "CREATE SCHEMA s");
    execute(s, "ALTER TYPE ct2 SET SCHEMA s");
    let def = rows(s, "SELECT pg_get_viewdef('w'), pg_get_viewdef('v')");
    assert_eq!(
        def,
        [[
            Datum::text(" SELECT q.*::tt2 AS q\n   FROM gt() q(x);"),
            Datum::text(" SELECT q.*::s.ct2 AS q\n   FROM g() q(x);"),
        ]]
    );
    assert_eq!(rows(s, "SELECT q::text FROM v"), [[Datum::text("(7)")]]);
    assert_eq!(rows(s, "SELECT count(*) FROM w"), [[Datum::Int8(0)]]);
    let types = rows(s, "SELECT count(*) FROM pg_depend WHERE classid = 'pg_rewrite'::regclass AND refclassid = 'pg_type'::regclass");
    assert_eq!(types, [[Datum::Int8(0)]]);
    // So the table can still change its columns.
    execute(s, "ALTER TABLE tt2 ADD COLUMN y int");
}

#[test]
fn view_over_the_whole_row_of_a_function_after_a_column_is_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE u(x int, y text)");
    execute(s, "INSERT INTO u VALUES (1, 'a')");
    execute(s, "CREATE FUNCTION gu() RETURNS SETOF u LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT * FROM u; END $$");
    execute(s, "CREATE VIEW v AS SELECT q FROM gu() q");
    execute(s, "ALTER TABLE u DROP COLUMN x");
    assert_eq!(rows(s, "SELECT q::text FROM v"), [[Datum::text("(a)")]]);
    let direct = rows(s, "SELECT q::text, (q).y, to_jsonb(q)::text FROM gu() q");
    assert_eq!(direct, [[Datum::text("(a)"), Datum::text("a"), Datum::text("{\"y\": \"a\"}")]]);
    execute(s, "ALTER TABLE u ADD COLUMN z int DEFAULT 5");
    assert_eq!(rows(s, "SELECT q::text FROM v"), [[Datum::text("(a,5)")]]);
}
