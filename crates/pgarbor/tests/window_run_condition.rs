//! A condition on a window result that stops the window early gives the rows PostgreSQL gives.
mod support;
use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn run_conditions_with_distinct_on_outer_columns_and_sub_selects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE g(g int, x int)");
    execute(s, "INSERT INTO g SELECT i % 2, i FROM generate_series(1, 6) i");
    execute(s, "CREATE VIEW vw AS SELECT x, row_number() OVER (ORDER BY x) rn FROM g");
    let cases = [
        (
            "SELECT count(*) FROM (SELECT DISTINCT ON (g) g, x, row_number() OVER (ORDER BY x DESC) rn FROM g ORDER BY g, x) s \
             WHERE rn <= 2",
            "[[Int8(0)]]",
        ),
        (
            "SELECT o.v, (SELECT count(*) FROM (SELECT x, row_number() OVER (ORDER BY x) rn FROM g) s WHERE rn <= o.v) \
             FROM (VALUES (1), (3)) o(v)",
            "[[Int4(1), Int8(1)], [Int4(3), Int8(3)]]",
        ),
        ("SELECT x FROM vw WHERE rn <= (SELECT 2)", "[[Int4(1)], [Int4(2)]]"),
        (
            "SELECT x FROM (SELECT x, row_number() OVER (ORDER BY x) rn FROM g) s WHERE rn <= (SELECT min(x) + 1 FROM g)",
            "[[Int4(1)], [Int4(2)]]",
        ),
        (
            "SELECT o.v, (SELECT count(*) FROM (SELECT row_number() OVER (ORDER BY x) rn FROM g) s \
             WHERE rn <= (SELECT o.v)) FROM (VALUES (2)) o(v)",
            "[[Int4(2), Int8(2)]]",
        ),
    ];
    for (query, expected) in cases {
        assert_eq!(format!("{:?}", rows(s, query)), expected, "{query}");
    }
}
