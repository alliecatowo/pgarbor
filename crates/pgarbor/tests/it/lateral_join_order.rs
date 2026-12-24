//! A join that a LATERAL item outside it could never be given its values in is not made (PG 18.7 `join_is_legal`), so
//! that the other orders are tried.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

#[test]
fn a_sub_list_that_reads_an_outer_join_is_planned() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE i4(f1 int); CREATE TABLE i8(q1 int8, q2 int8);
         INSERT INTO i4 VALUES (0), (123456), (-123456); INSERT INTO i8 VALUES (123, 456), (123456, 7);
         SET from_collapse_limit = 4",
    )
    .expect("setup");
    let found = rows(
        &mut s,
        "SELECT count(*) FROM i4 t1 LEFT JOIN i4 t2 ON true,
           LATERAL (SELECT t2.f1 OFFSET 0) s1 JOIN i8 t3 ON s1.f1 = t3.q1,
           LATERAL (SELECT t3.q2 OFFSET 0) s2
         WHERE s2.q2 > t1.f1",
    );
    assert_eq!(found, [[Datum::Int8(2)]]);
}
