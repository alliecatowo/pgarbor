//! The rows a rule's action reads show in `EXPLAIN` as in PostgreSQL 18.7, which has no sub-query of OLD and NEW.

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn a_rule_action_names_no_sub_query_of_its_own() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("create table hd(n text primary key, c text); create view hats as select * from hd").unwrap();
    s.simple_query("create rule up as on insert to hats do instead insert into hd values (new.n, new.c) on conflict (n) do nothing returning *").unwrap();
    let mut rows = |sql: &str| {
        let out = s.simple_query(sql).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("no rows: {sql}") };
        let cell = |d: &Datum| match d {
            Datum::Text(t) => t.trim().to_string(),
            other => format!("{other:?}"),
        };
        rows.iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join("|")).collect::<Vec<_>>()
    };
    let insert = "with data(n,c) as materialized (values ('a','green'),('b','blue')) insert into hats select * from data returning *";
    assert_eq!(rows(&format!("explain (costs off) {insert}")), [
        "Insert on hd",
        "Conflict Resolution: NOTHING",
        "Conflict Arbiter Indexes: hd_pkey",
        "CTE data",
        "->  Values Scan on \"*VALUES*\"",
        "->  CTE Scan on data",
    ]);
    assert_eq!(rows(insert), ["a|green", "b|blue"]);
}
