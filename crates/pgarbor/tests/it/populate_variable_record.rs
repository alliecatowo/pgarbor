//! `json(b)_populate_record(set)` over a `record` column whose shape differs from row to row. Expected
//! values are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn each_row_brings_its_own_shape() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let text = |v: &str| Datum::Text(v.to_string());
    let got = rows(
        &mut s,
        "SELECT json_populate_recordset(r, '[{\"f1\":\"10000\",\"f2\":\"20000\",\"f3\":\"30000\"}]')::text \
         FROM (VALUES (1, row(0,0)), (2, row(0,0,0)), (3, row(0,0))) v(i, r)",
    );
    assert_eq!(got, [[text("(10000,20000)")], [text("(10000,20000,30000)")], [text("(10000,20000)")]]);
    let got = rows(
        &mut s,
        "SELECT jsonb_populate_record(r, '{\"f1\": 7}')::text \
         FROM (VALUES (row(1, 2)), (row('a'::text, ARRAY[1], true))) v(r)",
    );
    assert_eq!(got, [[text("(7,2)")], [text("(7,{1},t)")]]);
}
