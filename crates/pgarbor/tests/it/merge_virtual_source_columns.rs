//! VIRTUAL generated columns of the source of MERGE, where the source has no row. Expected values come from PostgreSQL 18.6.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

/// The rows of the last statement, each written as a row.
fn rows(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" "),
        other => panic!("expected rows: {other:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (sql, expected) in cases {
        assert_eq!(rows(&mut s, sql), *expected, "{sql}");
    }
}

const TABLES: &str = "
    CREATE TABLE w (id int PRIMARY KEY, a int, k int GENERATED ALWAYS AS (coalesce(a, 7)) VIRTUAL, c text);
    CREATE TABLE x (id int, a int, k int GENERATED ALWAYS AS (coalesce(a, 9)) VIRTUAL);
    INSERT INTO w (id, a) VALUES (1, 1), (2, NULL), (3, 3);
    INSERT INTO x (id, a) VALUES (2, 5), (3, NULL), (4, 4);";

#[test]
fn they_are_null_beside_system_columns() {
    check(&[
        (
            "BEGIN; MERGE INTO w USING x ON w.id = x.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET c = 'n' RETURNING ROW(w.id, w.k, x.k, x.ctid)::text",
            "(1,1,,)",
        ),
        (
            "ROLLBACK; BEGIN; MERGE INTO w USING x ON w.id = x.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET c = 'm' RETURNING ROW(w.id, w.c, x.k, x, x.tableoid IS NULL)::text",
            "(1,m,,,t)",
        ),
        (
            "ROLLBACK; BEGIN; MERGE INTO w USING x ON w.id = x.id WHEN MATCHED THEN UPDATE SET a = x.k RETURNING ROW(w.id, w.a, x.k, x.xmin IS NULL)::text",
            "(2,5,5,f) (3,9,9,f)",
        ),
    ]);
}

#[test]
fn they_are_in_whole_rows_beside_system_columns() {
    check(&[
        (
            "SELECT r::text FROM (SELECT w.id, x, x.ctid IS NULL FROM w LEFT JOIN x ON w.id = x.id ORDER BY 1) r",
            "(1,,t) (2,\"(2,5,5)\",f) (3,\"(3,,9)\",f)",
        ),
        (
            "BEGIN; MERGE INTO w USING x ON w.id = x.id WHEN NOT MATCHED THEN INSERT (id, c) VALUES (x.id, x::text || x.ctid::text) RETURNING ROW(w.id, w.c, x)::text",
            "(4,\"(4,4,4)(0,3)\",\"(4,4,4)\")",
        ),
    ]);
}

#[test]
fn a_join_as_the_source_nulls_its_own_tables_only() {
    check(&[
        (
            "SET enable_hashjoin = on; MERGE INTO w USING (x LEFT JOIN x y ON x.id = y.a) ON w.id = x.id WHEN NOT MATCHED BY SOURCE THEN UPDATE SET c = 'n' RETURNING ROW(w.id, x.k, y.k)::text",
            "(1,9,)",
        ),
    ]);
}

/// PostgreSQL expands the whole row of a table inside such a source to a row of its columns, so it is a row of NULLs
/// and of what the VIRTUAL columns make of them, unless the join itself has no row of the table.
#[test]
fn a_join_as_the_source_has_whole_rows_of_its_columns() {
    const Y: &str = "CREATE TABLE y (id int, b int, v int GENERATED ALWAYS AS (coalesce(b, 3)) VIRTUAL);
                     INSERT INTO y (id, b) VALUES (2, 1), (4, NULL), (5, 5)";
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    execute(&mut s, Y);
    let merge = |join: &str, when: &str, returning: &str| {
        format!("BEGIN; MERGE INTO w USING x {join} y ON x.id = y.id ON w.id = x.id WHEN NOT MATCHED BY SOURCE {when} RETURNING {returning}::text")
    };
    let update = "THEN UPDATE SET c = 'n'";
    for (sql, expected) in [
        (merge("JOIN", update, "ROW(w.id, x, y)"), r#"(1,"(,,9)","(,,3)") (3,"(,,9)","(,,3)")"#),
        (merge("LEFT JOIN", update, "ROW(w.id, x, y, x.ctid)"), r#"(1,"(,,9)",,)"#),
        (merge("FULL JOIN", update, "ROW(w.id, x, y)"), "(1,,)"),
        // The names inside the join stay visible to the actions that have no row of it.
        (merge("JOIN", "AND NOT x IS NULL AND x.k = 9 THEN UPDATE SET c = x::text", "ROW(w.id, w.c, x IS NULL)"), r#"(1,"(,,9)",f) (3,"(,,9)",f)"#),
    ] {
        assert_eq!(rows(&mut s, &sql), expected, "{sql}");
        execute(&mut s, "ROLLBACK");
    }
}
