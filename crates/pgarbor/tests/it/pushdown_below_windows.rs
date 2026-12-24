//! Conditions on a sub-select with grouping sets or windows are not checked too early.

/// The rows of PostgreSQL 18.7.
#[test]
fn a_condition_is_not_checked_before_grouping_sets_or_windows() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = db.session("main", pgarbor::SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE pw (a bool)").unwrap();
    s.simple_query("INSERT INTO pw VALUES (true), (false), (NULL)").unwrap();
    let mut count = |sql: &str| {
        let out = s.simple_query(sql).unwrap();
        let pgarbor::StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
        rows.iter().map(|row| format!("{row:?}")).collect::<Vec<_>>()
    };
    let sets = count("SELECT * FROM (SELECT coalesce(a, false) AS k, count(*) OVER () FROM pw GROUP BY CUBE (a)) s WHERE k");
    assert_eq!(sets.len(), 1, "{sets:?}");
    let window = count("SELECT n FROM (SELECT coalesce(a, false) AS k, count(*) OVER () AS n FROM pw GROUP BY a) s WHERE k");
    assert!(window.len() == 1 && window[0].contains('3'), "{window:?}");
    let sorted = count("SELECT n FROM (SELECT a AS v, count(*) OVER () AS n FROM pw ORDER BY a::int) s WHERE v");
    assert!(sorted.len() == 1 && sorted[0].contains('3'), "{sorted:?}");
}
