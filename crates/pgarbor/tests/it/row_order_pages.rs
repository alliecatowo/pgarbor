//! A scan in physical order reads no further than its next row. Row order taken from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The pages a query asks for, from the cache or the file (PostgreSQL's `shared hit` + `read`), and its rows.
fn read(db: &Database, s: &mut Session, sql: &str) -> (u64, Vec<i32>) {
    let pages = || {
        let cache = db.engine().container().pager_stats().unwrap().cache;
        cache.hits + cache.misses
    };
    let before = pages();
    let got = rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Int4(i)] => *i,
            other => panic!("unexpected row of {sql}: {other:?}"),
        })
        .collect();
    (pages() - before, got)
}

#[test]
fn a_limit_over_moved_rows_does_not_read_the_table() {
    // Disable background autovacuum so a slow run cannot wake it at 60s and perturb global pager stats.
    let mut options = OpenOptions::in_memory();
    options.settings.push(("autovacuum".into(), "off".into()));
    let db = Database::create("row_order_pages.pga", options).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i int, p text)");
    execute(&mut s, "INSERT INTO t SELECT g, repeat('x', 50) FROM generate_series(1, 20000) g");
    let (table, all) = read(&db, &mut s, "SELECT i FROM t");
    assert_eq!(all, (1..=20000).collect::<Vec<_>>());

    execute(&mut s, "UPDATE t SET i = i");
    // PostgreSQL reads 208 of its 413 pages: every dead one, then the row.
    let (pages, got) = read(&db, &mut s, "SELECT i FROM t LIMIT 1");
    assert_eq!(got, [1]);
    assert!(pages < 250, "{pages} pages for one row of a table of {table}");

    execute(&mut s, "VACUUM t");
    execute(&mut s, "UPDATE t SET i = i");
    // The rows went into the freed space: PostgreSQL reads 2 pages, and starts with 19 and 20 because it
    // filled the last page's room first.
    let (pages, got) = read(&db, &mut s, "SELECT i FROM t LIMIT 2");
    assert_eq!(got, [19, 20]);
    assert!(pages < 30, "{pages} pages for two rows of a table of {table}");
    let (_, all) = read(&db, &mut s, "SELECT i FROM t");
    assert_eq!(all.len(), 20000);
}

#[test]
fn rows_in_place_among_moved_ones_keep_their_places() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i int)");
    execute(&mut s, "INSERT INTO t SELECT g FROM generate_series(1, 60) g");
    // A rolled back insert leaves a slot that no record covers.
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO t VALUES (0)");
    execute(&mut s, "ROLLBACK");
    execute(&mut s, "UPDATE t SET i = i WHERE i <= 30");
    execute(&mut s, "INSERT INTO t VALUES (61)");
    execute(&mut s, "UPDATE t SET i = i WHERE i = 40");
    execute(&mut s, "DELETE FROM t WHERE i = 31");
    let (_, got) = read(&db, &mut s, "SELECT i FROM t");
    let want: Vec<i32> = (32..=60).filter(|i| *i != 40).chain(1..=30).chain([61, 40]).collect();
    assert_eq!(got, want);
}
