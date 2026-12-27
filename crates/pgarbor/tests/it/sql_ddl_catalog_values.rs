//! Catalog values and deparsed text after DDL. Expectations come from PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

#[test]
fn like_copies_statistics_and_exclusion_constraints_and_replace_view_resets_options() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int, EXCLUDE USING btree (a WITH =))");
    execute(&mut s, "CREATE STATISTICS s ON a, b FROM t");
    execute(&mut s, "CREATE TABLE l (LIKE t INCLUDING ALL)");
    assert_eq!(
        rows(&mut s, "SELECT stxname::text FROM pg_statistic_ext ORDER BY 1"),
        vec![vec![text("l_a_b_stat")], vec![text("s")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'l'::regclass AND contype = 'x'"),
        vec![vec![text("l_a_excl")]]
    );

    execute(&mut s, "CREATE VIEW v WITH (security_invoker = true) AS SELECT 1 a");
    execute(&mut s, "CREATE OR REPLACE VIEW v AS SELECT 1 a");
    assert_eq!(rows(&mut s, "SELECT reloptions IS NULL FROM pg_class WHERE oid = 'v'::regclass"), vec![vec![
        Datum::Bool(true)
    ]]);
}

#[test]
fn pretty_constraint_and_index_definitions_drop_redundant_parentheses() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (f int, CONSTRAINT c CHECK (NOT (f IS NULL AND true)))");
    execute(&mut s, "CREATE INDEX i ON t ((f + 1)) WHERE f > 0 AND f IS NOT NULL");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid, true) FROM pg_constraint WHERE conname = 'c'"),
        vec![vec![text("CHECK (NOT (f IS NULL AND true))")]]
    );
    assert_eq!(rows(&mut s, "SELECT pg_get_indexdef('i'::regclass, 1, true)"), vec![vec![text("(f + 1)")]]);
    assert_eq!(
        rows(&mut s, "SELECT pg_get_indexdef('i'::regclass, 0, true)"),
        vec![vec![text("CREATE INDEX i ON t USING btree ((f + 1)) WHERE f > 0 AND f IS NOT NULL")]]
    );
}

#[test]
fn type_change_looks_up_exclusion_operators_again() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (c int, EXCLUDE USING btree (c WITH =))");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN c TYPE numeric(12,4)");
    let e = s.simple_query("INSERT INTO t VALUES (1.0)").expect_err("conflict");
    assert_eq!(e.sqlstate.code(), "23P01");
}

#[test]
fn stored_expressions_are_printed_as_postgresql_analyzes_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (d timestamptz CHECK (d IS DISTINCT FROM NULL), b varchar(10) CHECK (b IN ('a', 'b')))");
    execute(&mut s, "CREATE STATISTICS st ON d, (lower(b::text)) FROM t");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass ORDER BY conname"),
        vec![
            vec![text("CHECK (((b)::text = ANY ((ARRAY['a'::character varying, 'b'::character varying])::text[])))")],
            vec![text("CHECK ((d IS NOT NULL))")],
        ]
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_get_statisticsobjdef(oid) FROM pg_statistic_ext"),
        vec![vec![text("CREATE STATISTICS public.st ON d, lower(b::text) FROM t")]]
    );
}

#[test]
fn relation_flags_stay_set_until_analyze() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE t (b int REFERENCES p)");
    execute(&mut s, "CREATE INDEX i ON t (b)");
    execute(&mut s, "DROP INDEX i");
    execute(&mut s, "ALTER TABLE t DROP CONSTRAINT t_b_fkey");
    let flags = "SELECT hasindexes, hastriggers FROM pg_tables WHERE tablename = 't'";
    assert_eq!(rows(&mut s, flags), vec![vec![Datum::Bool(true), Datum::Bool(true)]]);
    execute(&mut s, "ANALYZE t");
    assert_eq!(rows(&mut s, flags), vec![vec![Datum::Bool(false), Datum::Bool(false)]]);
}

#[test]
fn dropped_columns_keep_their_physical_layout() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int, a text COMPRESSION lz4)");
    execute(&mut s, "ALTER TABLE t DROP COLUMN a");
    let sql = "SELECT attstorage::text, attcollation::int, attlen::int, attcompression::text FROM pg_attribute \
               WHERE attrelid = 't'::regclass AND attnum = 2";
    assert_eq!(rows(&mut s, sql), vec![vec![text("x"), Datum::Int4(100), Datum::Int4(-1), text("l")]]);
}

#[test]
fn index_rows_describe_what_the_index_stores() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int[], b int, s text)");
    execute(&mut s, "CREATE INDEX i ON t (a) INCLUDE (b)");
    execute(&mut s, "CREATE INDEX h ON t USING hash (s)");
    assert_eq!(
        rows(&mut s, "SELECT attndims::int FROM pg_attribute WHERE attrelid = 'i'::regclass ORDER BY attnum"),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(0)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT indoption::text FROM pg_index WHERE indexrelid = 'i'::regclass"),
        vec![vec![text("0")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT atttypid::regtype::text FROM pg_attribute WHERE attrelid = 'h'::regclass"),
        vec![vec![text("integer")]]
    );
}

#[test]
fn stable_defaults_of_added_columns_become_missing_values() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int)");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    execute(&mut s, "ALTER TABLE t ADD COLUMN a text DEFAULT current_user, ADD COLUMN c int[] DEFAULT ARRAY[1,2]");
    assert_eq!(
        rows(&mut s, "SELECT atthasmissing FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 1"),
        vec![vec![Datum::Bool(true)], vec![Datum::Bool(true)]]
    );
    assert_eq!(rows(&mut s, "SELECT a = current_user, c::text FROM t"), vec![vec![Datum::Bool(true), text("{1,2}")]]);
}

#[test]
fn a_null_default_under_a_length_conversion_is_stored() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE y (f varchar(5)[] DEFAULT NULL, h int DEFAULT NULL)");
    assert_eq!(
        rows(&mut s, "SELECT column_default::text FROM information_schema.columns WHERE table_name = 'y' ORDER BY ordinal_position"),
        vec![vec![text("NULL::character varying[]")], vec![Datum::Null]]
    );
}

#[test]
fn domain_view_and_inheritance_catalog_values() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN d AS int[]");
    execute(&mut s, "CREATE TABLE t (b text COLLATE \"C\", a int NOT NULL)");
    execute(&mut s, "CREATE VIEW v AS SELECT b FROM t");
    execute(&mut s, "CREATE TABLE h () INHERITS (t)");
    execute(&mut s, "ALTER TABLE h ADD NOT NULL a NOT VALID");
    execute(&mut s, "CREATE STATISTICS st ON a, b FROM t");
    execute(&mut s, "ALTER STATISTICS st SET STATISTICS 0");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE bigint");
    assert_eq!(
        rows(&mut s, "SELECT data_type::text FROM information_schema.domains WHERE domain_name = 'd'"),
        vec![vec![text("integer[]")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT collation_name::text FROM information_schema.columns WHERE table_name = 'v'"),
        vec![vec![text("C")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT conislocal FROM pg_constraint WHERE conrelid = 'h'::regclass"),
        vec![vec![Datum::Bool(true)]]
    );
    assert_eq!(rows(&mut s, "SELECT stxstattarget IS NULL FROM pg_statistic_ext"), vec![vec![Datum::Bool(true)]]);
}
