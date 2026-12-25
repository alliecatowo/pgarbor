//! A join that reads a BRIN index through a bitmap scan, once for every outer row. The answer is what PostgreSQL 18.7
//! gives for the same statements.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn an_outer_join_reads_a_brin_index_again_for_every_outer_row() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE a (d date); CREATE TABLE b (d date); CREATE INDEX b_d ON b USING brin (d)");
    execute(s, "INSERT INTO a VALUES ('2020-01-07'), ('2019-12-31'); SET enable_seqscan = off");
    assert_eq!(seen(s, "SELECT a.d::text, b.d::text FROM a LEFT JOIN b ON a.d = b.d ORDER BY 1"), "2019-12-31|NULL; 2020-01-07|NULL");
}
