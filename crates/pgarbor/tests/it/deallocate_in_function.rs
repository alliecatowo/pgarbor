//! `DEALLOCATE` run by `DO` or a function (PostgreSQL 18.6).
use pgarbor::{Database, SessionOptions};

#[test]
fn a_block_deallocates_and_prepares_again() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let mut run = |sql: &str| s.simple_query(sql).map(drop).map_err(|e| e.sqlstate.code().to_string());
    run("prepare p as select 1").expect("prepare");
    run("do $$ begin deallocate p; prepare p as select 2; end $$").expect("replace");
    run("execute p").expect("execute");
    run("do $$ begin deallocate all; end $$").expect("all");
    assert_eq!(run("execute p"), Err("26000".to_string()));
    assert_eq!(run("do $$ begin deallocate p; end $$"), Err("26000".to_string()));
}
