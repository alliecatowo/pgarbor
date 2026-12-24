//! A btree on an address answers "is contained in this network" (PG `match_network_function`). The expected plan is
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn containment_in_a_network_bounds_the_index_search() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i inet)");
    execute(&mut s, "CREATE INDEX ti ON t (i)");
    execute(&mut s, "SET enable_seqscan = off");
    let plan: Vec<String> = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE i << '192.168.1.0/24'")
        .iter()
        .filter_map(|r| match r.first() {
            Some(Datum::Text(t)) => Some(t.trim().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        plan,
        [
            "Bitmap Heap Scan on t",
            "Filter: (i << '192.168.1.0/24'::inet)",
            "->  Bitmap Index Scan on ti",
            "Index Cond: ((i > '192.168.1.0/24'::inet) AND (i <= '192.168.1.255'::inet))",
        ]
    );
}
