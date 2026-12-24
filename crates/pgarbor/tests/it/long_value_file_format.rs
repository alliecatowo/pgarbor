//! The stored form of rows with long values (amendment `exec-toast-values`) against database files of the
//! versions before and after it.
use pgarbor::{Database, OpenOptions, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect(sql);
    match &out.last().expect("statement").result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|d| match d {
                Datum::Int4(n) => n.to_string(),
                Datum::Int8(n) => n.to_string(),
                Datum::Text(t) => t.to_string(),
                other => format!("{other:?}"),
            }).collect::<Vec<_>>().join("|"))
            .collect(),
        other => panic!("expected rows from {sql}: {other:?}"),
    }
}

/// Feature bits of the newest superblock slot of the file.
fn feature_flags(path: &std::path::Path) -> u64 {
    let bytes = std::fs::read(path).expect("read");
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("word"));
    // The commit sequence is at offset 48 of a superblock slot (format/superblock.rs); offset 24 holds page_size.
    let seq = |slot: usize| word(slot + 48);
    let newest = if seq(4096) > seq(0) { 4096 } else { 0 };
    word(newest + 16)
}

/// `FEATURE_LONG_VALUES`.
const LONG: u64 = 1 << 33;

const CONTENT: &str = "select id, length(c), md5(c), length(e), md5(e) from t order by id";

/// `tests/fixtures/long-values-acd39219.pga` was written by the build of commit acd39219, which keeps long
/// values in rows with the old header. PostgreSQL 18.6 is not involved: the values are what was inserted.
#[test]
fn file_written_before_long_value_headers_opens_with_the_same_rows() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/long-values-acd39219.pga"), &path).expect("copy");
    let db = Database::open(&path, OpenOptions::default()).expect("open");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let memory = Database::in_memory().expect("create");
    let mut fresh = memory.session("main", SessionOptions::default()).expect("session");
    fresh.simple_query(FIXTURE_SQL).expect("fill");
    let expected = rows(&mut fresh, CONTENT);
    assert_eq!(expected.len(), 3);
    assert_eq!(rows(&mut s, CONTENT), expected);
    assert_eq!(feature_flags(&path) & LONG, 0);
    // An old row is still updated, rewritten and compacted.
    s.simple_query("update t set c = c where id = 1").expect("update");
    s.simple_query("vacuum full t").expect("vacuum");
    assert_eq!(rows(&mut s, CONTENT), expected);
    db.compact().expect("compact");
    assert_eq!(rows(&mut s, CONTENT), expected);
}

/// What the old build ran to write the fixture.
const FIXTURE_SQL: &str = "create table t (id int primary key, c text, e text);
alter table t alter e set storage external;
insert into t values (1, repeat('a', 10000), repeat('b', 10000));
insert into t values (2, (select string_agg(md5(g::text), '' order by g) from generate_series(1, 300) g), 'short');
insert into t values (3, 'x', 'y');
insert into t values (4, repeat('d', 9000), 'gone');
update t set c = repeat('c', 12000) where id = 3;
delete from t where id = 4;";

#[test]
fn only_a_file_with_long_values_requires_the_feature_and_keeps_it() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("new.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("create table t (id int, x text); insert into t values (1, 'short')").expect("short");
    assert_eq!(feature_flags(&path) & LONG, 0);
    s.simple_query("insert into t values (2, repeat('a', 10000))").expect("long");
    // Required bit 33: a build that does not know it refuses the file ("unsupported features").
    assert_eq!(feature_flags(&path) & LONG, LONG);
    db.compact().expect("compact");
    assert_eq!(feature_flags(&path) & LONG, LONG);
    drop(s);
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(rows(&mut s, "select id, length(x) from t order by id"), ["1|5", "2|10000"]);
    s.simple_query("delete from t").expect("delete");
    assert_eq!(feature_flags(&path) & LONG, LONG);
}

#[test]
fn a_rolled_back_long_value_does_not_require_the_feature() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("rolled-back.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("create table t (id int, x text)").expect("create");
    s.simple_query("begin; insert into t values (1, repeat('a', 10000)); rollback").expect("rollback");
    s.simple_query("insert into t values (2, 'short')").expect("short");
    assert_eq!(feature_flags(&path) & LONG, 0);
    s.simple_query("begin; savepoint s; insert into t values (3, repeat('a', 10000)); rollback to s").expect("savepoint");
    s.simple_query("insert into t values (4, 'short'); commit").expect("commit");
    assert_eq!(feature_flags(&path) & LONG, 0);
    s.simple_query("begin; savepoint s; insert into t values (5, repeat('a', 10000)); release s; commit").expect("release");
    assert_eq!(feature_flags(&path) & LONG, LONG);
}
