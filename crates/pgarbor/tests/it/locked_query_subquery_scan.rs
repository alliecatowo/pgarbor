//! Beside `FOR UPDATE`, a sub-select that is not locked keeps its `Subquery Scan` (plans of PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn an_unlocked_sub_select_keeps_its_scan_only_beside_a_lock() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("create table d(id int, t text); create table l(id int primary key)").unwrap();
    let mut scans = |sql: &str| {
        let out = s.simple_query(&format!("explain (costs off) {sql}")).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("no plan: {sql}") };
        let named = |row: &Vec<Datum>| matches!(&row[0], Datum::Text(line) if line.trim() == "->  Subquery Scan on s");
        rows.iter().filter(|row| named(row)).count()
    };
    let join = "select * from l, (select id from d order by t) s where s.id = l.id";
    assert_eq!(scans(join), 0);
    assert_eq!(scans(&format!("{join} for update of l")), 1);
    assert_eq!(scans(&format!("{join} for key share of l")), 1);
}
