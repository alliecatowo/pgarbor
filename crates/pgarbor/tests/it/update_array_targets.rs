//! Subscripted `SET` targets below `WITH` and beside multiple-column items (expected values from
//! PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, session};

#[test]
fn subscripted_targets_below_with_and_beside_sub_selects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int[], id int)");
    execute(s, "INSERT INTO t VALUES ('{1,2}', 1)");
    let mut now = |sql: &str| {
        execute(s, sql);
        crate::support::seen(s, "SELECT a::text || ' ' || id FROM t")
    };
    assert!(now("WITH x AS (SELECT 1) UPDATE t SET a[1] = 5").contains("{5,2} 1"));
    assert!(now("WITH x AS (UPDATE t SET a[1] = 6 RETURNING *) SELECT * FROM x").contains("{6,2} 1"));
    assert!(now("PREPARE p AS WITH x AS (SELECT 9 v) UPDATE t SET a[2] = v FROM x").contains("{6,2} 1"));
    assert!(now("EXECUTE p").contains("{6,9} 1"));
    assert!(now("UPDATE t SET a[1] = 0, (a[2], id) = (SELECT 7, 8)").contains("{0,7} 8"));
    assert!(now("UPDATE t SET (a[2], id) = (SELECT 70, 80), a[1] = 1").contains("{1,70} 80"));
}
