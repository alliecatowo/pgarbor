//! Transaction ids of new and old files, `relfrozenxid` and `datfrozenxid`. Expected behaviour was
//! taken from a fresh PostgreSQL 18.6 cluster: `datfrozenxid` 744, `txid_status(743)` NULL, a new
//! table's `relfrozenxid` the transaction that created it, and frozen rows keep their `xmin`.
use crate::support;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use support::{execute, rows, session};

/// The one value of a query over a text column.
fn value(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).remove(0).remove(0) {
        pgarbor_types::Datum::Text(t) => t,
        pgarbor_types::Datum::Null => "-".to_string(),
        other => panic!("expected text from {sql}: {other:?}"),
    }
}

const RELFROZEN: &str = "SELECT relfrozenxid::text FROM pg_class WHERE relname = 't'";
const DATFROZEN: &str = "SELECT datfrozenxid::text FROM pg_database WHERE datname = current_database()";

#[test]
fn new_file_starts_where_initdb_leaves_a_cluster_and_vacuum_freezes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    assert_eq!(value(&mut s, DATFROZEN), "744");
    assert_eq!(
        value(&mut s, "SELECT concat_ws(' ', coalesce(txid_status(3), '-'), coalesce(txid_status(743), '-'), txid_status(744), txid_status(2))"),
        "- - committed committed"
    );
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TABLE t (a int)");
    let created = value(&mut s, "SELECT txid_current()::text");
    execute(&mut s, "COMMIT");
    assert_eq!(value(&mut s, RELFROZEN), created);
    execute(&mut s, "CREATE TABLE p (a int) PARTITION BY LIST (a)");
    assert_eq!(value(&mut s, "SELECT relfrozenxid::text FROM pg_class WHERE relname = 'p'"), "0");

    execute(&mut s, "INSERT INTO t VALUES (1)");
    let inserted = value(&mut s, "SELECT xmin::text FROM t");
    // A plain VACUUM leaves a young row unfrozen.
    execute(&mut s, "VACUUM t");
    assert_eq!(value(&mut s, RELFROZEN), inserted);
    execute(&mut s, "VACUUM FREEZE t");
    let frozen: u32 = value(&mut s, RELFROZEN).parse().expect("xid");
    assert!(frozen > inserted.parse().expect("xid"));
    assert_eq!(value(&mut s, "SELECT xmin::text FROM t"), inserted);

    execute(&mut s, "TRUNCATE t");
    assert!(value(&mut s, RELFROZEN).parse::<u32>().expect("xid") > frozen);
    assert_eq!(value(&mut s, DATFROZEN), "744");
    execute(&mut s, "VACUUM FREEZE");
    assert!(value(&mut s, DATFROZEN).parse::<u32>().expect("xid") > frozen);
    assert_eq!(value(&mut s, "SELECT txid_status(744)"), "committed");
}

/// `tests/fixtures/xid-baseline-3.pga` was written by the build of commit 899b33726, whose ids began
/// at 3: two rows of one transaction in `t`.
#[test]
fn file_written_before_the_horizon_keeps_its_ids_and_rows() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/xid-baseline-3.pga"), &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(value(&mut s, "SELECT string_agg(concat_ws(' ', xmin, a), '; ' ORDER BY a) FROM t"), "6 1; 6 2");
    assert_eq!(value(&mut s, DATFROZEN), "3");
    assert_eq!(value(&mut s, "SELECT txid_status(3)"), "committed");
    assert!(value(&mut s, "SELECT txid_current()::text").parse::<u32>().expect("xid") < 100);
}

fn number(s: &mut Session, sql: &str) -> u64 {
    value(s, sql).parse().expect("xid")
}

/// PostgreSQL never freezes past the oldest transaction still running, a prepared one included: its
/// rows stay newer than `relfrozenxid` after it commits.
#[test]
fn vacuum_freeze_stops_at_the_oldest_running_transaction() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("horizon.pga");
    let options = || OpenOptions { max_prepared_transactions: 2, ..OpenOptions::default() };
    let db = Database::create(&path, options()).expect("create");
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE t (a int)");
    execute(&mut a, "BEGIN");
    execute(&mut a, "INSERT INTO t VALUES (7)");
    execute(&mut b, "VACUUM FREEZE");
    execute(&mut a, "COMMIT");
    let xmin = number(&mut b, "SELECT xmin::text FROM t");
    assert!(number(&mut b, RELFROZEN) <= xmin);
    assert!(number(&mut b, DATFROZEN) <= xmin);
    execute(&mut b, "VACUUM t");
    assert_eq!(number(&mut b, RELFROZEN), xmin);

    execute(&mut a, "BEGIN");
    execute(&mut a, "INSERT INTO t VALUES (8)");
    execute(&mut a, "PREPARE TRANSACTION 'p1'");
    drop((a, b));
    drop(db);
    let db = Database::open(&path, options()).expect("reopen");
    let mut b = session(&db, "main");
    execute(&mut b, "VACUUM FREEZE");
    execute(&mut b, "COMMIT PREPARED 'p1'");
    let xmin = number(&mut b, "SELECT xmin::text FROM t WHERE a = 8");
    execute(&mut b, "VACUUM t");
    assert!(number(&mut b, RELFROZEN) <= xmin);
}

/// A table created or emptied while an older transaction writes takes that transaction's id as
/// `relfrozenxid` (PostgreSQL's `RecentXmin`).
#[test]
fn new_storage_is_frozen_up_to_the_oldest_running_transaction() {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE w (a int)");
    execute(&mut a, "CREATE TABLE tr (a int)");
    execute(&mut a, "BEGIN");
    execute(&mut a, "INSERT INTO w VALUES (1)");
    let older = number(&mut a, "SELECT txid_current()::text");
    execute(&mut b, "CREATE TABLE c (a int)");
    execute(&mut b, "CREATE TABLE made AS SELECT 1 AS a");
    execute(&mut b, "TRUNCATE tr");
    for table in ["c", "made", "tr"] {
        let sql = format!("SELECT relfrozenxid::text FROM pg_class WHERE relname = '{table}'");
        assert_eq!(number(&mut b, &sql), older, "{table}");
    }
    execute(&mut a, "INSERT INTO c VALUES (1)");
    execute(&mut a, "COMMIT");
    assert_eq!(number(&mut b, "SELECT xmin::text FROM c"), older);
}

/// A role that may not vacuum the catalogs leaves them, and with them `datfrozenxid`, where they were.
#[test]
fn vacuum_freeze_of_a_role_without_rights_leaves_the_catalogs() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE ROLE bob");
    let catalog = "SELECT relfrozenxid::text FROM pg_class WHERE relname = 'pg_class'";
    let before = (value(&mut s, catalog), value(&mut s, DATFROZEN));
    execute(&mut s, "SET ROLE bob");
    execute(&mut s, "VACUUM FREEZE");
    execute(&mut s, "RESET ROLE");
    assert_eq!((value(&mut s, catalog), value(&mut s, DATFROZEN)), before);
}
