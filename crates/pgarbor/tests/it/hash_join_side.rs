//! Which input a hash join puts into its table decides the order of its rows. Results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn update_from_returns_the_rows_in_the_order_of_the_probed_table() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(&dir.path().join("side.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    // Never analyzed: the key of t is unique, so t is the table to hash, although u's scan is estimated smaller.
    execute(
        &mut s,
        "CREATE TABLE t(id int PRIMARY KEY, lvl int, w text); CREATE TABLE u(uid int PRIMARY KEY, tid int, x int); \
         INSERT INTO t SELECT i, i, 'w' || i FROM generate_series(1, 10) i; \
         INSERT INTO u SELECT i, (i * 7) % 11, i FROM generate_series(1, 20) i",
    );
    let update = "UPDATE t SET lvl = 1 FROM u WHERE u.tid = t.id AND u.uid <= 10 RETURNING t.id";
    let ids: Vec<Datum> = rows(&mut s, update).into_iter().flatten().collect();
    assert_eq!(ids, [7, 3, 10, 6, 2, 9, 5, 1, 8, 4].map(Datum::Int4));
}
