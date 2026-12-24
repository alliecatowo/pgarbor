//! Room on heap pages is used again where PostgreSQL uses it, and never while a transaction can still see
//! what was there. The `ctid`s are those PostgreSQL 18.6 returns for the same statements.

use std::path::Path;

use pgarbor::{Database, OpenOptions, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

/// The rows of the last statement, their values separated by spaces.
fn query(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect(sql);
    let show = |d: &Datum| match d {
        Datum::Int4(n) => n.to_string(),
        Datum::Int8(n) => n.to_string(),
        Datum::Text(t) => t.to_string(),
        other => format!("{other:?}"),
    };
    match &out.last().expect("statement").result {
        StatementResult::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(show).collect::<Vec<_>>().join(" ")).collect(),
        _ => Vec::new(),
    }
}

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn half_empty(s: &mut Session) {
    query(s, "create table t (id int) with (autovacuum_enabled = off)");
    query(s, "insert into t select g from generate_series(1, 600) g");
    query(s, "delete from t where id % 2 = 0");
}

fn added(s: &mut Session, id: i32) -> Vec<String> {
    query(s, &format!("insert into t values ({id})"));
    query(s, &format!("select ctid::text from t where id = {id}"))
}

#[test]
fn a_slot_a_running_transaction_sees_is_not_used_again() {
    let db = Database::in_memory().expect("create");
    let (mut s, mut reader) = (session(&db), session(&db));
    query(&mut s, "create table t (id int) with (autovacuum_enabled = off)");
    query(&mut s, "insert into t select g from generate_series(1, 600) g");
    query(&mut reader, "begin isolation level repeatable read");
    assert_eq!(query(&mut reader, "select ctid::text from t where id = 5"), ["(0,5)"]);
    query(&mut s, "delete from t where id = 5");
    query(&mut s, "vacuum t");
    assert_eq!(added(&mut s, 601), ["(2,149)"]);
    assert_eq!(query(&mut reader, "select id from t where ctid = '(0,5)'"), ["5"]);
    query(&mut reader, "commit");
    query(&mut s, "vacuum t");
    assert_eq!(added(&mut s, 602), ["(0,5)"]);
}

#[test]
fn updates_of_one_row_stay_on_its_page() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    query(&mut s, "create table one (i int) with (autovacuum_enabled = off)");
    query(&mut s, "insert into one values (0)");
    for _ in 0..700 {
        query(&mut s, "update one set i = i + 1");
    }
    assert_eq!(query(&mut s, "select i, pg_relation_size('one') from one"), ["700 8192"]);
}

#[test]
fn room_that_vacuum_found_is_known_after_a_restart() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("room.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db);
        half_empty(&mut s);
        query(&mut s, "vacuum t");
        assert_eq!(added(&mut s, 1001), ["(0,2)"]);
    }
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db);
    assert_eq!(added(&mut s, 1002), ["(0,4)"]);
    assert_eq!(query(&mut s, "select count(*), sum(id) from t"), ["302 92003"]);
}

/// `tests/fixtures/free-slots-899b.pga`: a build before the room per page wrote the table of [`half_empty`]
/// and vacuumed it, leaving a list of empty slots.
#[test]
fn a_file_with_a_slot_list_of_an_older_build_opens_and_reuses_it() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/free-slots-899b.pga");
    std::fs::copy(fixture, &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = session(&db);
    assert_eq!(query(&mut s, "select count(*), sum(id) from t"), ["300 90000"]);
    assert_eq!(added(&mut s, 1001), ["(0,2)"]);
    query(&mut s, "vacuum t");
    assert_eq!(added(&mut s, 1002), ["(0,4)"]);
    assert_eq!(query(&mut s, "select count(*), sum(id) from t"), ["302 92003"]);
}

/// Rows deleted at the end of the last page: their line pointers are used again, each only once, across
/// restarts.
#[test]
fn room_at_the_end_of_the_table_is_used_once_across_restarts() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("end.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db);
        query(&mut s, "create table t (id int) with (autovacuum_enabled = off)");
        query(&mut s, "insert into t select g from generate_series(1, 600) g");
        query(&mut s, "delete from t where id > 500");
        query(&mut s, "vacuum t");
    }
    for (id, ctid) in [(1001, "(2,49)"), (1002, "(2,50)"), (1003, "(2,51)")] {
        let db = Database::open(&path, OpenOptions::default()).expect("open");
        assert_eq!(added(&mut session(&db), id), [ctid]);
    }
}

/// The size of a table, the pages its `ctid`s name and what VACUUM truncates are one layout.
#[test]
fn sizes_follow_the_ctids_through_updates_and_vacuum() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let size = "select pg_relation_size('s') / 8192, max(ctid)::text from s";
    query(&mut s, "create table s (i int, t text) with (autovacuum_enabled = off)");
    query(&mut s, "insert into s select g, repeat('x', g % 90) from generate_series(1, 5000) g");
    assert_eq!(query(&mut s, "select pg_relation_size('s') / 8192"), ["50"]);
    query(&mut s, "update s set i = i where i % 2 = 0");
    assert!(query(&mut s, size)[0].starts_with("75 (74,"));
    query(&mut s, "vacuum s");
    query(&mut s, "delete from s where ctid >= '(20,0)'");
    query(&mut s, "vacuum s");
    assert!(query(&mut s, size)[0].starts_with("20 (19,"));
    query(&mut s, "insert into s select g, 'z' from generate_series(1, 3000) g");
    assert!(query(&mut s, size)[0].starts_with("24 (23,"));
}

/// PostgreSQL 18.6 keeps about 20 dead rows of a row updated 500 times: pruning takes the others out of
/// `n_dead_tup`, which autovacuum goes by.
#[test]
fn versions_that_pruning_removed_are_no_longer_counted_dead() {
    let db = pgarbor::Database::create("pruned.pga", pgarbor::OpenOptions::in_memory()).unwrap();
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, n int, pad text) WITH (autovacuum_enabled = off)");
    crate::support::execute(&mut s, "INSERT INTO t VALUES (1, 0, repeat('x', 200))");
    for _ in 0..500 {
        crate::support::execute(&mut s, "UPDATE t SET n = n + 1");
    }
    let dead = crate::support::rows(&mut s, "SELECT n_dead_tup < 100 FROM pg_stat_user_tables WHERE relname = 't'");
    assert_eq!(dead, vec![vec![pgarbor::Datum::Bool(true)]]);
}
