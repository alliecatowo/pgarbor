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
