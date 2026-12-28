use crate::support;

use support::{execute, rows};

#[test]
fn aclitem_input_requires_existing_roles() {
    let (_db, mut s) = crate::support::open_main();
    for sql in ["SELECT 'nosuchrole=r/postgres'::aclitem", "SELECT 'postgres=r/nosuchrole'::aclitem"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, "role \"nosuchrole\" does not exist");
    }
    execute(&mut s, "CREATE ROLE reader");
    rows(&mut s, "SELECT 'reader=r/postgres'::aclitem, '=r/postgres'::aclitem");
}
