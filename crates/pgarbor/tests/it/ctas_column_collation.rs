//! `CREATE TABLE AS`, `SELECT INTO` and `CREATE TABLE AS EXECUTE` give each new column the collation its
//! query derives, as a view does. Expected values were taken from PostgreSQL 18.6.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn create_table_as_keeps_the_collation_of_each_output_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, r#"CREATE TABLE c(a text COLLATE "C", b varchar(3) COLLATE "POSIX")"#);
    execute(&mut s, "CREATE TABLE d AS SELECT * FROM c");
    execute(&mut s, r#"CREATE TABLE e AS SELECT a || 'x' AS a2, a FROM c"#);
    execute(&mut s, "SELECT * INTO f FROM c");
    execute(&mut s, "PREPARE p AS SELECT a FROM c");
    execute(&mut s, "CREATE TABLE g AS EXECUTE p");
    execute(&mut s, "CREATE TABLE h AS SELECT a, b FROM c WITH NO DATA");
    execute(&mut s, "CREATE TABLE j(x, y) AS SELECT b, a FROM c");
    let got = rows(
        &mut s,
        "SELECT c.relname::text, a.attname::text, k.collname::text FROM pg_attribute a \
         JOIN pg_collation k ON k.oid = a.attcollation JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname IN ('d', 'e', 'f', 'g', 'h', 'j') AND a.attnum > 0 ORDER BY 1, 2",
    );
    let text = |t: &str| Datum::Text(t.into());
    let expected: Vec<Vec<Datum>> = [
        ("d", "a", "C"),
        ("d", "b", "POSIX"),
        ("e", "a", "C"),
        ("e", "a2", "C"),
        ("f", "a", "C"),
        ("f", "b", "POSIX"),
        ("g", "a", "C"),
        ("h", "a", "C"),
        ("h", "b", "POSIX"),
        ("j", "x", "POSIX"),
        ("j", "y", "C"),
    ]
    .iter()
    .map(|(r, a, k)| vec![text(r), text(a), text(k)])
    .collect();
    assert_eq!(got, expected);
}
