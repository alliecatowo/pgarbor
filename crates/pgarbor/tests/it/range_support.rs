//! `element <@ constant range` becomes comparisons with the bounds. Expected text is PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn containment_in_a_constant_range_is_planned_as_comparisons() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (i int)");
    execute(&mut s, "SET DateStyle = 'Postgres, MDY'");
    let mut plan = |sql: &str| -> Vec<String> {
        rows(&mut s, sql)
            .iter()
            .filter_map(|r| match r.first() {
                Some(Datum::Text(t)) => Some(t.trim().to_string()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        plan("EXPLAIN (COSTS OFF) SELECT * FROM r WHERE i <@ int4range '[1,5)'"),
        ["Seq Scan on r", "Filter: ((i >= 1) AND (i < 5))"]
    );
    assert_eq!(
        plan("EXPLAIN (COSTS OFF) SELECT * FROM r WHERE daterange '[2000-01-01,)' @> date '1999-01-01' + i"),
        ["Seq Scan on r", "Filter: (('01-01-1999'::date + i) >= '01-01-2000'::date)"]
    );
}
