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

#[test]
fn a_whole_row_beside_system_columns_keeps_virtual_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE a (id int, x int, k text GENERATED ALWAYS AS ('k' || coalesce(id::text, '-')) VIRTUAL);
         CREATE TABLE b (x int); INSERT INTO a (id, x) VALUES (1, 1); INSERT INTO b VALUES (1), (2);
         CREATE TABLE ma (id int, x int);
         CREATE TABLE mb (id int, x int, h int GENERATED ALWAYS AS (coalesce(x, 5)) VIRTUAL);
         INSERT INTO ma VALUES (8, 8); INSERT INTO mb VALUES (1, 1)",
    );
    let text = |v: &str| vec![vec![Datum::Text(v.into())]];
    for (query, expected) in [
        ("SELECT string_agg(ROW(p, p.ctid)::text, ' ' ORDER BY q.x) FROM a p RIGHT JOIN b q ON p.x = q.x", r#"("(1,1,k1)","(0,1)") (,)"#),
        (
            "SELECT string_agg(ROW(p, p.k, p.tableoid::regclass, p.id)::text, ' ' ORDER BY q.x) FROM a p FULL JOIN b q ON p.x = q.x",
            r#"("(1,1,k1)",k1,a,1) (,,,)"#,
        ),
    ] {
        assert_eq!(rows(&mut s, query), text(expected), "{query}");
    }
    let merged = rows(
        &mut s,
        "MERGE INTO ma p USING mb q ON p.id = q.id
         WHEN NOT MATCHED BY TARGET AND q IS NOT NULL THEN INSERT VALUES (q.h, q.id)
         WHEN NOT MATCHED BY SOURCE AND p.id > 0 THEN UPDATE SET x = 0
         RETURNING concat_ws(' ', q::text, q.tableoid::regclass::text, q.h::text, p.id::text, p.x::text)",
    );
    let mut merged: Vec<String> = merged.iter().map(|r| format!("{:?}", r[0])).collect();
    merged.sort();
    let want = |v: &str| format!("{:?}", Datum::Text(v.into()));
    assert_eq!(merged, [want("(1,1,1) mb 1 1 1"), want("8 0")]);
}
