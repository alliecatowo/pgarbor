//! A partition key whose operator class takes a type that the column's is binary-coercible to (`oid_ops` on `int4`) is
//! ordered by that class: -1 is the largest value. Results from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql).into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("not text: {other:?}"),
    }).collect()
}

fn error(s: &mut Session, sql: &str) -> pgarbor::PgError {
    s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"))
}

const PLACED: &str = "SELECT tableoid::regclass::text || ' ' || a::text FROM r ORDER BY tableoid::regclass::text, a";

#[test]
fn range_partitions_of_int4_under_oid_ops() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int4) PARTITION BY RANGE (a oid_ops);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (100);
        CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (100) TO (-100);
        CREATE TABLE r3 PARTITION OF r FOR VALUES FROM (-100) TO (-1);
        CREATE TABLE rd PARTITION OF r DEFAULT;
        INSERT INTO r VALUES (0), (99), (100), (2000000000), (-101), (-100), (-2), (-1)");
    assert_eq!(
        lines(&mut s, PLACED),
        ["r1 0", "r1 99", "r2 -101", "r2 100", "r2 2000000000", "r3 -100", "r3 -2", "rd -1"]
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM r WHERE a::oid >= 3000000000"),
        [
            "Append",
            "  ->  Seq Scan on r2 r_1",
            "        Filter: ((a)::oid >= '3000000000'::oid)",
            "  ->  Seq Scan on r3 r_2",
            "        Filter: ((a)::oid >= '3000000000'::oid)",
            "  ->  Seq Scan on rd r_3",
            "        Filter: ((a)::oid >= '3000000000'::oid)",
        ]
    );
    // The `<` of `int4` is no member of the class's family: it prunes nothing, and the partitions are not in its order.
    assert_eq!(lines(&mut s, "SELECT a::text FROM r WHERE a < 5 ORDER BY r.a"), ["-101", "-100", "-2", "-1", "0"]);
    let empty = error(&mut s, "CREATE TABLE rbad PARTITION OF r FOR VALUES FROM (-1) TO (5)");
    assert_eq!(empty.detail.as_deref(), Some("Specified lower bound ('-1') is greater than or equal to upper bound (5)."));
    let overlap = error(&mut s, "CREATE TABLE rlap PARTITION OF r FOR VALUES FROM (-200) TO (-50)");
    assert_eq!(overlap.message, "partition \"rlap\" would overlap partition \"r2\"");
}
