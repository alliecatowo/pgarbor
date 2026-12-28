//! LOCK and DECLARE in the implicit transaction of a multi-statement query. Observed on
//! PostgreSQL 18.6, which refuses only the savepoint commands there.

use crate::support;

use support::execute;

#[test]
fn an_implicit_block_serves_lock_and_declare_but_not_savepoints() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t()");
    execute(&mut s, "LOCK TABLE t; SELECT 1");
    execute(&mut s, "SELECT 1; DECLARE c CURSOR FOR SELECT 1; FETCH 1 FROM c");
    let err = s.simple_query("SELECT 1; SAVEPOINT a").expect_err("savepoint");
    assert_eq!(err.message, "SAVEPOINT can only be used in transaction blocks");
}
