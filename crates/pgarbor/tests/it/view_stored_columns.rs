//! A view keeps its meaning after its relations gain or lose columns, and prints as PostgreSQL 18.6 does.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

#[test]
fn columns_added_under_a_using_join_are_renamed_apart() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt7 (x int, y int)");
    execute(&mut s, "CREATE TABLE tt8 (x int, z int)");
    execute(&mut s, "CREATE VIEW v(a,b,c,d,e) AS SELECT * FROM tt7 FULL JOIN tt8 USING (x), tt8 tt8x");
    execute(&mut s, "ALTER TABLE tt7 ADD COLUMN z int");
    assert!(rows(&mut s, "SELECT * FROM v").is_empty());
    assert_eq!(
        rows(&mut s, "SELECT pg_get_viewdef('v')"),
        [[text(
            " SELECT x AS a,\n    tt7.y AS b,\n    tt8.z AS c,\n    tt8x.x_1 AS d,\n    tt8x.z AS e\n   \
             FROM (tt7\n     FULL JOIN tt8 USING (x)),\n    tt8 tt8x(x_1, z);"
        )]]
    );
}

#[test]
fn column_alias_list_follows_a_dropped_column() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t1 (p int, q int, r int)");
    execute(&mut s, "INSERT INTO t1 VALUES (1, 2, 3)");
    execute(&mut s, "CREATE VIEW v AS SELECT a, c FROM t1 x(a, b, c)");
    execute(&mut s, "ALTER TABLE t1 DROP COLUMN q");
    assert_eq!(rows(&mut s, "SELECT * FROM v"), [[Datum::Int4(1), Datum::Int4(3)]]);
    assert_eq!(rows(&mut s, "SELECT pg_get_viewdef('v')"), [[text(" SELECT a,\n    c\n   FROM t1 x(a, c);")]]);
}

#[test]
fn attribute_added_to_a_function_row_type_is_not_nameable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE ct AS (x int, y int)");
    execute(&mut s, "CREATE FUNCTION fr() RETURNS SETOF ct LANGUAGE sql AS 'select 1, 2'");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM ROWS FROM (fr(), generate_series(1, 1)) WITH ORDINALITY");
    execute(&mut s, "ALTER TYPE ct ADD ATTRIBUTE generate_series int");
    execute(&mut s, "CREATE OR REPLACE FUNCTION fr() RETURNS SETOF ct LANGUAGE sql AS 'select 1, 2, 3'");
    assert_eq!(
        rows(&mut s, "SELECT * FROM v"),
        [[Datum::Int4(1), Datum::Int4(2), Datum::Int4(1), Datum::Int8(1)]]
    );
}

#[test]
fn a_column_added_under_an_outer_using_join_is_not_merged() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt11 (x int, y int)");
    execute(&mut s, "CREATE TABLE tt12 (x int, z int)");
    execute(&mut s, "CREATE TABLE tt13 (z int, q int)");
    execute(&mut s, "CREATE VIEW v AS SELECT x, y, z, q FROM (tt11 JOIN tt12 USING (x)) JOIN tt13 USING (z)");
    execute(&mut s, "ALTER TABLE tt11 ADD COLUMN z int");
    assert!(rows(&mut s, "SELECT * FROM v").is_empty());
    assert_eq!(
        rows(&mut s, "SELECT pg_get_viewdef('v', true)"),
        [[text(
            " SELECT tt11.x,\n    tt11.y,\n    tt12.z,\n    tt13.q\n   FROM tt11 tt11(x, y, z_1)\n     \
             JOIN tt12 USING (x)\n     JOIN tt13 USING (z);"
        )]]
    );
}

#[test]
fn a_sequence_read_by_a_view_is_not_dropped_from_under_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE uv_seq");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM uv_seq");
    assert!(s.execute("DROP SEQUENCE uv_seq", &[]).is_err());
    execute(&mut s, "DROP SEQUENCE uv_seq CASCADE");
    assert!(rows(&mut s, "SELECT 1 FROM pg_class WHERE relname = 'v'").is_empty());
}
