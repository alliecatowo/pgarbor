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
