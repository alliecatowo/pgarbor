//! `temp_buffers` (PostgreSQL `storage/buffer/localbuf.c`): open cursors pin pages of temporary tables.
use crate::support::{execute, session};
use pgarbor::Database;

#[test]
fn cursors_cannot_pin_more_temporary_pages_than_temp_buffers() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "SET temp_buffers = 100",
        "CREATE TEMP TABLE t (a int, b text)",
        "INSERT INTO t SELECT g, repeat('a', 200) FROM generate_series(1, 10000) g",
        "BEGIN",
    ] {
        execute(&mut s, sql);
    }
    let pin = |s: &mut _, page: u32| {
        execute(s, &format!("DECLARE c_{page} CURSOR FOR SELECT ctid FROM t WHERE ctid >= '({page},1)'"));
        s.simple_query(&format!("FETCH NEXT FROM c_{page}")).map(drop)
    };
    for page in 0..100 {
        pin(&mut s, page).expect("within temp_buffers");
    }
    let e = pin(&mut s, 100).expect_err("one page too many");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("53000", "no empty local buffer available"));
    execute(&mut s, "ROLLBACK");
    // Closing the cursors released their pins.
    execute(&mut s, "SELECT count(*) FROM t");
    let e = s.simple_query("SET temp_buffers = 200").expect_err("after use");
    assert_eq!(e.sqlstate.code(), "22023");
}
