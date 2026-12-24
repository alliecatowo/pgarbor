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
    assert!(s.simple_query("DROP SEQUENCE uv_seq").is_err());
    execute(&mut s, "DROP SEQUENCE uv_seq CASCADE");
    assert!(rows(&mut s, "SELECT 1 FROM pg_class WHERE relname = 'v'").is_empty());
}

/// A reference to a WITH query keeps its column alias list in the stored view. Text as PostgreSQL 18.6 prints it.
#[test]
fn a_renamed_with_query_reference_is_stored_with_its_column_list() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for (name, body) in [
        ("v1", "WITH w AS (SELECT 1 AS n) SELECT * FROM w AS q(z)"),
        ("v2", "WITH w(n) AS (SELECT 1) SELECT * FROM w q(z)"),
        ("v3", "WITH w AS (SELECT 1 AS n) SELECT * FROM w AS w(z)"),
    ] {
        crate::support::execute(&mut s, &format!("CREATE VIEW {name} AS {body}"));
        assert_eq!(crate::support::rows(&mut s, &format!("SELECT z FROM {name}")), [[pgarbor_types::Datum::Int4(1)]], "{name}");
    }
    let text = crate::support::rows(&mut s, "SELECT pg_get_viewdef('v1')");
    let pgarbor_types::Datum::Text(text) = &text[0][0] else { panic!("no text") };
    assert!(text.ends_with("SELECT z\n   FROM w q(z);"), "{text}");
}

/// PostgreSQL 18.7's text: a literal that `XMLELEMENT` and `XMLFOREST` are given stays without a type,
/// and only `PRETTY_PAREN` leaves `IS DOCUMENT` without parentheses.
#[test]
fn xml_literals_and_is_document_print_as_postgres_prints_them() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(
        &mut s,
        "CREATE VIEW v AS SELECT xmlelement(name a, xmlattributes('k' AS k), 'x'::text, 'y'), 'q' IS NOT DOCUMENT AS n, \
         (xml '<a/>' IS DOCUMENT) OR false AS o, xmlforest('z' AS f, NULL AS g)",
    );
    for (pretty, n, o) in [
        (false, "(NOT ('q'::xml IS DOCUMENT))", "(('<a/>'::xml IS DOCUMENT) OR false)"),
        (true, "NOT 'q'::xml IS DOCUMENT", "'<a/>'::xml IS DOCUMENT OR false"),
    ] {
        let text = crate::support::rows(&mut s, &format!("SELECT pg_get_viewdef('v', {pretty})"));
        let expected = format!(
            " SELECT XMLELEMENT(NAME a, XMLATTRIBUTES('k' AS k), 'x'::text, 'y') AS \"xmlelement\",\n    {n} AS n,\n    \
             {o} AS o,\n    XMLFOREST('z' AS f, NULL::unknown AS g) AS \"xmlforest\";"
        );
        assert_eq!(text, [[pgarbor_types::Datum::Text(expected)]]);
    }
}
