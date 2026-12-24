//! `WITHOUT OVERLAPS` keys with scalar columns of `btree_gist` (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, session};

#[test]
fn scalar_key_column_takes_the_btree_equality_strategy() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE EXTENSION btree_gist");
    execute(s, "CREATE TABLE w(id int, valid int4range, PRIMARY KEY (id, valid WITHOUT OVERLAPS))");
    execute(s, "INSERT INTO w VALUES (1, '[1,5)'), (1, '[5,9)'), (2, '[1,5)')");
    let error = s.simple_query("INSERT INTO w VALUES (1, '[4,6)')").unwrap_err();
    assert_eq!(error.message, "conflicting key value violates exclusion constraint \"w_pkey\"");
}
