//! Composite values that outlive a change of their row type, as PostgreSQL 18.7 reports them.
use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

const STALE: &str = "22P07 row type of datum tuple was altered after the datum's creation";

#[test]
fn a_variable_is_refused_once_a_field_of_its_type_changed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b bytea)");
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r t; BEGIN r := ROW(1, 'x'::bytea)::t; ALTER TYPE t ALTER ATTRIBUTE b TYPE text; RETURN r::text; END $$");
    assert_eq!(seen(&mut s, "SELECT f()"), STALE);
}

#[test]
fn an_added_attribute_leaves_earlier_values_readable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b bytea)");
    execute(&mut s, "CREATE TABLE r (v t)");
    execute(&mut s, "INSERT INTO r VALUES (ROW(1, 'x'))");
    execute(&mut s, "ALTER TYPE t ADD ATTRIBUTE c text");
    assert_eq!(seen(&mut s, "SELECT v::text, (v).b::text FROM r"), "(1,\"\\\\x78\",)|\\x78");
}

#[test]
fn an_index_is_not_dropped_while_it_is_rebuilt_concurrently() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i int); INSERT INTO t VALUES (1)");
    execute(&mut s, "CREATE FUNCTION g() RETURNS void LANGUAGE plpgsql AS 'begin drop index if exists public.other; end'");
    execute(&mut s, "CREATE FUNCTION f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'begin perform public.g(); return $1; end'");
    execute(&mut s, "CREATE INDEX one ON t (f(i)); CREATE INDEX other ON t (i)");
    assert_eq!(
        seen(&mut s, "REINDEX TABLE CONCURRENTLY t"),
        "55006 cannot DROP INDEX \"other\" because it is being used by active queries in this session"
    );
}

#[test]
fn a_domain_check_cannot_alter_the_table_whose_statistics_are_restored() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (id uuid)");
    execute(&mut s, "CREATE FUNCTION f(uuid) RETURNS boolean LANGUAGE plpgsql AS 'begin alter table public.r alter column id type text; return true; end'");
    execute(&mut s, "CREATE DOMAIN d AS uuid CHECK (f(VALUE)); ALTER TABLE r ALTER COLUMN id TYPE d");
    assert_eq!(
        seen(&mut s, "SELECT pg_restore_attribute_stats('schemaname', 'public', 'relname', 'r', 'attname', 'id', 'inherited', false, 'most_common_vals', '{00000000-0000-0000-0000-000000000000}'::text, 'most_common_freqs', '{1}'::real[])"),
        "55006 cannot ALTER TABLE \"r\" because it is being used by active queries in this session"
    );
}

/// Expected rows are what PostgreSQL 18.7 prints after its warning.
#[test]
fn a_stale_value_is_read_as_the_new_types_under_warn() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET composite_type_mismatch = warn");
    for (n, (attributes, row, change, expected)) in [
        ("a int, b int", "1, 2", "ALTER ATTRIBUTE a TYPE float4", "(1e-45,2)"),
        ("a text, b int", "'abc', 7", "ALTER ATTRIBUTE a TYPE int", "(1667391753,7)"),
        ("a text, b int", "'abc', 7", "ALTER ATTRIBUTE a TYPE bytea", "(\"\\\\x616263\",7)"),
        ("a text, b int8", "'abcdefg', 3", "ALTER ATTRIBUTE a TYPE int8", "(7450754115369591057,3)"),
    ]
    .into_iter()
    .enumerate()
    {
        execute(&mut s, &format!("CREATE TYPE t{n} AS ({attributes})"));
        execute(&mut s, &format!("CREATE FUNCTION f{n}() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r t{n}; BEGIN r := ROW({row})::t{n}; ALTER TYPE t{n} {change}; RETURN r::text; END $$"));
        assert_eq!(seen(&mut s, &format!("SELECT f{n}()")), expected);
    }
}

#[test]
fn as_many_fields_as_live_attributes_are_not_taken_for_the_live_ones() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c2 AS (a int, b int)");
    execute(&mut s, "CREATE TABLE u (w c2[])");
    execute(&mut s, "INSERT INTO u VALUES (ARRAY[ROW(3, 4)]::c2[])");
    execute(&mut s, "ALTER TYPE c2 DROP ATTRIBUTE a");
    execute(&mut s, "ALTER TYPE c2 ADD ATTRIBUTE z text");
    execute(&mut s, "CREATE FUNCTION g() RETURNS text LANGUAGE plpgsql AS $$ DECLARE x c2[]; y c2; BEGIN SELECT w INTO x FROM u; y := x[1]; RETURN y::text || ' ' || y.b; END $$");
    assert_eq!(seen(&mut s, "SELECT g()"), "(4,) 4");

    execute(&mut s, "CREATE TYPE c AS (a text, b text, n int)");
    execute(&mut s, "ALTER TYPE c DROP ATTRIBUTE a");
    execute(&mut s, "CREATE FUNCTION h() RETURNS text LANGUAGE plpgsql AS $$ DECLARE r c; BEGIN r := ROW('x', 1); ALTER TYPE c ADD ATTRIBUTE d int; RETURN r::text; END $$");
    assert_eq!(seen(&mut s, "SELECT h()"), "(x,1,)");
}

/// A row variable holds the live attributes, a value the places of the dropped ones too.
#[test]
fn a_row_variable_takes_the_live_attributes_of_a_value() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS (a int, b int, n int)");
    execute(&mut s, "ALTER TYPE e DROP ATTRIBUTE a");
    execute(&mut s, "CREATE FUNCTION f(p e) RETURNS text LANGUAGE plpgsql AS $$ DECLARE r e; BEGIN r := p; RETURN concat_ws(' ', p, p.b, r, r.b); END $$");
    assert_eq!(seen(&mut s, "SELECT f(ROW(1, 2))"), "(1,2) 1 (1,2) 1");
}
