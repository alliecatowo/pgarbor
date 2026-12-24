//! A child of an inheritance tree that goes away while a REPEATABLE READ change of the parent waits
//! for it; values from PostgreSQL 18.7.

use crate::support::{execute, seen, session, while_waiting};
use pgarbor::Database;

fn check(gone: &str, change: &str, expected: &str, left: &str) {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    a.simple_query(
        "create table p(a int); create table c1() inherits (p); create table c3() inherits (p);
         insert into p values (1); insert into c1 values (10); insert into c3 values (10000)",
    )
    .expect("setup");
    execute(&mut a, "begin");
    execute(&mut a, gone);
    let shown = while_waiting(&db, &["begin isolation level repeatable read", change, "commit"], || execute(&mut a, "commit"));
    assert_eq!(shown[1], expected, "{gone}; {change}");
    assert_eq!(seen(&mut a, "select tableoid::regclass::text, a from p order by 2"), left, "{gone}; {change}");
}

#[test]
fn a_dropped_or_truncated_child_is_passed_over() {
    let update = "update p set a = a + 1 returning tableoid::regclass::text, a";
    let delete = "delete from p returning tableoid::regclass::text, a";
    check("drop table c1", update, "p|2; c3|10001", "p|2; c3|10001");
    check("drop table c1", delete, "p|1; c3|10000", "");
    check("truncate c1", update, "p|2; c3|10001", "p|2; c3|10001");
    check("truncate c1", delete, "p|1; c3|10000", "");
    // A row that another transaction deletes from a child that stays is still a conflict.
    check("delete from c1", update, "40001 could not serialize access due to concurrent delete", "p|1; c3|10000");
}
