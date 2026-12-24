//! `EXPLAIN (VERBOSE)` of a scan under `ProjectSet` lists the whole table row, or only the columns read where the table
//! has a dropped column or a system column is read (lines of PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn scan_under_project_set_lists_what_postgresql_does() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("create table t(a int, b int, c int); create index on t(a); insert into t select i,i,i from generate_series(1,2000) i").unwrap();
    s.simple_query("create table d(a int, b int, c int); alter table d drop column b; analyze t; analyze d").unwrap();
    let mut outputs = |query: &str| {
        let out = s.simple_query(&format!("explain (verbose, costs off) {query}")).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("no plan: {query}") };
        let output = |row: &Vec<Datum>| match &row[0] {
            Datum::Text(line) => line.trim().strip_prefix("Output: ").map(str::to_string),
            _ => None,
        };
        rows.iter().filter_map(output).collect::<Vec<_>>()
    };
    for (query, scan) in [
        ("select a, b, generate_series(1,3) from t order by a limit 7", "a, b, c"),
        ("select b, generate_series(1,3) from t where a < 3", "a, b, c"),
        ("select a, generate_series(1,3) from d where c > 1", "a"),
        ("select ctid, generate_series(1,3) from t", "ctid"),
    ] {
        assert_eq!(outputs(query).last().map(String::as_str), Some(scan), "{query}");
    }
}
