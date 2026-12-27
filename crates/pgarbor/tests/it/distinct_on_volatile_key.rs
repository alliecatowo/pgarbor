//! DISTINCT ON and ORDER BY naming the same volatile target evaluate it once per row, and
//! deduplicate and sort on that one value (PostgreSQL 18.6).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_shared_volatile_key_is_computed_once_per_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int4)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2), (3)");
    execute(&mut s, "CREATE SEQUENCE sq");
    // PostgreSQL: the key takes 1, 2, 3 (one nextval per row), so DISTINCT ON keeps the rows with keys 0 and 1.
    let got = rows(
        &mut s,
        "SELECT DISTINCT ON (nextval('sq') / 2) nextval('sq') / 2 AS k, generate_series(1, 2) AS g FROM t ORDER BY k",
    );
    let want: Vec<Vec<Datum>> = vec![
        vec![Datum::Int8(0), Datum::Int4(1)],
        vec![Datum::Int8(0), Datum::Int4(2)],
        vec![Datum::Int8(1), Datum::Int4(1)],
        vec![Datum::Int8(1), Datum::Int4(2)],
    ];
    assert_eq!(got, want);
    assert_eq!(rows(&mut s, "SELECT last_value FROM sq"), vec![vec![Datum::Int8(3)]]);
}
