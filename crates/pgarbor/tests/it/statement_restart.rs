//! A statement that is run again because the catalog changed under it has written nothing the first time:
//! each statement applies once, as in PostgreSQL.
use std::time::{Duration, Instant};

use crate::support::*;
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;

fn ints(s: &mut Session, sql: &str) -> Vec<i64> {
    rows(s, sql)
        .iter()
        .map(|r| match r[0] {
            Datum::Int8(n) => n,
            Datum::Int4(n) => n.into(),
            ref other => panic!("a number expected: {other:?}"),
        })
        .collect()
}

/// Run `sql` in a transaction that waits for row 2 after it has written row 1, and analyze another
/// table meanwhile. Returns what the statement returned and what its transaction then sees.
fn interrupted_by_analyze(sql: &'static str) -> (Vec<i64>, Vec<i64>) {
    let db = Database::create("restart.pga", OpenOptions::in_memory()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int, long text)");
    execute(&mut s, "ALTER TABLE t ALTER long SET STORAGE EXTERNAL");
    execute(&mut s, "INSERT INTO t SELECT g, 0, repeat('x', 5000) FROM generate_series(1, 3) g");
    execute(&mut s, "CREATE TABLE other (a int)");
    let mut holder = session(&db, "main");
    execute(&mut holder, "BEGIN");
    execute(&mut holder, "UPDATE t SET v = v WHERE id = 2");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            let mut writer = session(&db, "main");
            execute(&mut writer, "BEGIN");
            let returned = ints(&mut writer, sql);
            (returned, ints(&mut writer, "SELECT v FROM t ORDER BY id"))
        });
        let start = Instant::now();
        while ints(&mut s, "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'") == [0] {
            assert!(start.elapsed() < Duration::from_secs(30), "the writer never waited");
            std::thread::sleep(Duration::from_millis(10));
        }
        execute(&mut s, "ANALYZE other");
        execute(&mut holder, "COMMIT");
        running.join().unwrap()
    })
}

#[test]
fn an_update_is_applied_once() {
    let (returned, seen) = interrupted_by_analyze("UPDATE t SET v = v + 1, long = repeat('y', 5000) RETURNING v");
    assert_eq!((returned, seen), (vec![1, 1, 1], vec![1, 1, 1]));
}

#[test]
fn a_delete_returns_every_row_it_removes() {
    let (mut returned, seen) = interrupted_by_analyze("DELETE FROM t RETURNING id");
    returned.sort();
    assert_eq!((returned, seen), (vec![1, 2, 3], vec![]));
}
