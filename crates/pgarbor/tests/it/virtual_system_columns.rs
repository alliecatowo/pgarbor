//! A VIRTUAL generated column is NULL where a join has no row for its table, also in a statement that reads system
//! columns and in MERGE. Results are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn virtual_columns_are_null_with_system_columns_and_in_merge() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE a (id int); INSERT INTO a VALUES (1), (2);
         CREATE TABLE g (id int, v int GENERATED ALWAYS AS (coalesce(id, 0) + 100) VIRTUAL); INSERT INTO g VALUES (1);
         CREATE TABLE m (id int, got int);
         MERGE INTO m USING a LEFT JOIN g USING (id) ON m.id = a.id WHEN NOT MATCHED THEN INSERT VALUES (a.id, g.v);
         CREATE TABLE n (id int); INSERT INTO n VALUES (101), (102);
         MERGE INTO n USING g ON n.id = g.v WHEN MATCHED THEN DELETE",
    );
    let text = |v: &str| vec![vec![Datum::Text(v.into())]];
    for (query, expected) in [
        ("SELECT string_agg(ROW(a.id, g.v, g.ctid)::text, ' ' ORDER BY a.id) FROM a LEFT JOIN g USING (id)", "(1,101,\"(0,1)\") (2,,)"),
        ("SELECT string_agg(ROW(id, got)::text, ' ' ORDER BY id) FROM m", "(1,101) (2,)"),
        ("SELECT string_agg(id::text, ',') FROM n", "102"),
    ] {
        assert_eq!(rows(&mut s, query), text(expected), "{query}");
    }
}
