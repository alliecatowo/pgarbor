use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn aclitem_input_requires_existing_roles() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for sql in ["SELECT 'nosuchrole=r/postgres'::aclitem", "SELECT 'postgres=r/nosuchrole'::aclitem"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, "role \"nosuchrole\" does not exist");
    }
    execute(&mut s, "CREATE ROLE reader");
    rows(&mut s, "SELECT 'reader=r/postgres'::aclitem, '=r/postgres'::aclitem");
}
