//! `VACUUM (PROCESS_MAIN FALSE, FULL)` rewrites only the TOAST table: its file node changes, the table's does not
//! (PG `vacuum_rel` with `rewrite_toast`).

use crate::support::session;
use pgarbor::Database;

#[test]
fn vacuum_full_without_main_gives_the_toast_table_a_new_file_node() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE vt (a text); INSERT INTO vt VALUES (repeat('x', 5000))").expect("setup");
    let main = "SELECT relfilenode::text FROM pg_class WHERE relname = 'vt'";
    let toast = "SELECT t.relfilenode::text FROM pg_class c, pg_class t WHERE c.reltoastrelid = t.oid AND c.relname = 'vt'";
    let before_main = format!("{:?}", s.simple_query(main).expect("main"));
    let before_toast = format!("{:?}", s.simple_query(toast).expect("toast"));
    s.simple_query("VACUUM (PROCESS_MAIN FALSE, FULL) vt").expect("vacuum");
    assert_eq!(format!("{:?}", s.simple_query(main).expect("main")), before_main);
    assert_ne!(format!("{:?}", s.simple_query(toast).expect("toast")), before_toast);
}
