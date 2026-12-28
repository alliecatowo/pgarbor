//! Roles are cluster-wide: a catalog read for any database must see the shared rows (kept in database 5).
use crate::support::execute;

use crate::support::db_connect as connect;

#[test]
fn a_role_made_in_one_database_is_visible_from_another() {
    let (db, mut main) = crate::support::open_main();
    execute(&mut main, "CREATE DATABASE d_shared TEMPLATE template0");
    execute(&mut main, "CREATE ROLE r_shared");
    // Connecting to d_shared reads its catalog, which holds no role rows of its own.
    let mut other = connect(&db, "d_shared");
    execute(&mut other, "SET SESSION AUTHORIZATION r_shared");
    execute(&mut other, "RESET SESSION AUTHORIZATION");
    execute(&mut other, "SET SESSION AUTHORIZATION postgres");
}
