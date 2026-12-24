//! A window function of a sub-query takes a run condition when its argument reads a column that a pull-up below turns
//! into a sub-select; one written in the call refuses it (plans and rows of PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn run_condition_over_a_pulled_up_sub_select() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    let mut rows = |sql: &str| {
        let out = s.simple_query(sql).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("no rows: {sql}") };
        let cell = |d: &Datum| match d {
            Datum::Text(t) => t.trim().to_string(),
            Datum::Int4(n) => n.to_string(),
            other => format!("{other:?}"),
        };
        rows.iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join("|")).collect::<Vec<_>>()
    };
    let pulled = "select c from (select ntile(s1.x) over () c from (select (select 1) x) s1) s where c = 1";
    assert_eq!(rows(&format!("explain (costs off) {pulled}")), [
        "Subquery Scan on s",
        "Filter: (s.c = 1)",
        "->  WindowAgg",
        "Window: w1 AS (ROWS UNBOUNDED PRECEDING)",
        "Run Condition: (ntile((InitPlan 1).col1) OVER w1 <= 1)",
        "InitPlan 1",
        "->  Result",
        "->  Result",
    ]);
    assert_eq!(rows(pulled), ["1"]);
    let written = "select c from (select ntile((select 1)) over () c) s where c = 1";
    let plan = rows(&format!("explain (costs off) {written}"));
    assert!(!plan.iter().any(|line| line.starts_with("Run Condition")), "{plan:?}");
    assert_eq!(rows(written), ["1"]);
}
