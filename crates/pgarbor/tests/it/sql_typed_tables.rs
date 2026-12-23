//! ALTER TYPE on a composite type that typed tables were made from (PG `find_typed_table_dependencies`).
use crate::support::*;
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn alter_type_of_a_typed_table_needs_cascade() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE comp AS (a int)");
    execute(&mut s, "CREATE TABLE tt OF comp");
    for sql in [
        "ALTER TYPE comp ADD ATTRIBUTE b int",
        "ALTER TYPE comp ADD ATTRIBUTE b int RESTRICT",
        "ALTER TYPE comp ADD ATTRIBUTE a int",
        "ALTER TYPE comp DROP ATTRIBUTE IF EXISTS nope",
        "ALTER TYPE comp ALTER ATTRIBUTE a TYPE bigint",
        "ALTER TYPE comp RENAME ATTRIBUTE nope TO q",
        "ALTER TYPE comp ADD ATTRIBUTE b int CASCADE, ADD ATTRIBUTE c int",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "2BP01", "{sql}");
        assert_eq!(error.message, "cannot alter type \"comp\" because it is the type of a typed table", "{sql}");
    }
    let columns = "SELECT attname::text FROM pg_attribute WHERE attrelid = 'tt'::regclass AND attnum > 0 \
                   AND NOT attisdropped ORDER BY attnum";
    let names = |n: &[&str]| n.iter().map(|n| vec![Datum::Text((*n).into())]).collect::<Vec<_>>();
    execute(&mut s, "ALTER TYPE comp ADD ATTRIBUTE b int CASCADE");
    assert_eq!(rows(&mut s, columns), names(&["a", "b"]));
    execute(&mut s, "ALTER TYPE comp RENAME ATTRIBUTE b TO c CASCADE");
    assert_eq!(rows(&mut s, columns), names(&["a", "c"]));
    execute(&mut s, "ALTER TYPE comp DROP ATTRIBUTE c CASCADE");
    assert_eq!(rows(&mut s, columns), names(&["a"]));
}

#[test]
fn changing_an_attribute_type_converts_the_rows_and_defaults_of_typed_tables() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE comp AS (gone int, a int, b text); ALTER TYPE comp DROP ATTRIBUTE gone");
    execute(&mut s, "CREATE TABLE tt OF comp (a WITH OPTIONS DEFAULT 7); CREATE INDEX ON tt (a)");
    execute(&mut s, "INSERT INTO tt VALUES (1, 'x')");
    execute(&mut s, "ALTER TYPE comp ALTER ATTRIBUTE a TYPE text CASCADE");
    execute(&mut s, "INSERT INTO tt(b) VALUES ('y')");
    let text = |v: &str| Datum::Text(v.into());
    assert_eq!(rows(&mut s, "SELECT a, b FROM tt ORDER BY b"), [[text("1"), text("x")], [text("7"), text("y")]]);
    assert_eq!(rows(&mut s, "SELECT b FROM tt WHERE a = '1'"), [[text("x")]]);
    let error = s.simple_query("ALTER TYPE comp ALTER ATTRIBUTE b TYPE int CASCADE").expect_err("no assignment cast");
    assert_eq!(error.sqlstate.code(), "42804");
    assert_eq!(error.message, "column \"b\" cannot be cast automatically to type integer");
}

/// `ALTER TABLE ... OF` and `NOT OF`. Messages are PostgreSQL 18.6's.
#[test]
fn a_table_takes_and_leaves_a_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TYPE c AS (a int, b text); CREATE TYPE c2 AS (a int, x text); CREATE TYPE c3 AS (a int); \
         CREATE TYPE c4 AS (a int, b varchar); CREATE TYPE c5 AS (a int, b text, z int); CREATE TYPE e AS ENUM ('x'); \
         CREATE TABLE t (a int, gone int, b text); ALTER TABLE t DROP COLUMN gone; CREATE TABLE p (a int, b text); \
         CREATE TABLE ch () INHERITS (p); CREATE VIEW v AS SELECT 1 AS a",
    );
    for (sql, state, message) in [
        ("ALTER TABLE t OF e", "42809", "type e is not a composite type"),
        ("ALTER TABLE t OF nope", "42704", "type \"nope\" does not exist"),
        ("ALTER TABLE t OF p", "42809", "type p is the row type of another table"),
        ("ALTER TABLE v OF c", "42809", "ALTER action OF cannot be performed on relation \"v\""),
        ("ALTER TABLE ch OF c", "42809", "typed tables cannot inherit"),
        ("ALTER TABLE t OF c2", "42804", "table has column \"b\" where type requires \"x\""),
        ("ALTER TABLE t OF c3", "42804", "table has extra column \"b\""),
        ("ALTER TABLE t OF c4", "42804", "table \"t\" has different type for column \"b\""),
        ("ALTER TABLE t OF c5", "42804", "table is missing column \"z\""),
        ("ALTER TABLE t NOT OF", "42809", "\"t\" is not a typed table"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
    }
    let of = "SELECT reloftype::regtype::text FROM pg_class WHERE relname = 't'";
    execute(&mut s, "ALTER TABLE t OF c");
    assert_eq!(rows(&mut s, of), [[Datum::Text("c".into())]]);
    assert!(s.simple_query("ALTER TABLE t ADD COLUMN q int").is_err(), "a typed table has the columns of its type");
    execute(&mut s, "ALTER TABLE t NOT OF; ALTER TABLE t ADD COLUMN q int");
    assert_eq!(rows(&mut s, of), [[Datum::Text("-".into())]]);
}
