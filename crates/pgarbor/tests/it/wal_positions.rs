//! WAL positions come from the commits of the database file. File names and errors are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn position(s: &mut Session) -> i64 {
    let row = rows(s, "SELECT pg_current_wal_lsn(), pg_current_wal_insert_lsn(), pg_current_wal_flush_lsn()").remove(0);
    let [Datum::Int8(write), Datum::Int8(insert), Datum::Int8(flush)] = row[..] else { panic!("{row:?}") };
    assert_eq!((write, write), (insert, flush));
    write
}

#[test]
fn the_position_grows_with_each_commit_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    let start = position(&mut s);
    assert!(start > 0);
    execute(&mut s, "CREATE TABLE t (id int)");
    let created = position(&mut s);
    assert!(created > start);
    assert_eq!(position(&mut s), created, "a query writes nothing");
    execute(&mut s, "BEGIN; INSERT INTO t VALUES (1)");
    assert_eq!(position(&mut s), created, "nothing is written before the commit");
    execute(&mut s, "ROLLBACK");
    assert_eq!(position(&mut s), created);
    execute(&mut s, "INSERT INTO t VALUES (1)");
    let inserted = position(&mut s);
    assert!(inserted > created);
    drop(s);
    db.close().unwrap();
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    assert_eq!(position(&mut s), inserted);
    execute(&mut s, "INSERT INTO t VALUES (2)");
    assert!(position(&mut s) > inserted);
}

#[test]
fn file_names_are_arithmetic_over_the_position() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "DO $$ BEGIN
           ASSERT pg_walfile_name('0/0') = '000000010000000000000000';
           ASSERT pg_walfile_name('0/1FFFFFF') = '000000010000000000000001';
           ASSERT pg_walfile_name('0/2000000') = '000000010000000000000002';
           ASSERT (SELECT (file_name, file_offset) = ('000000010000000500000002', 16)
                   FROM pg_walfile_name_offset('5/2000010'));
           ASSERT (SELECT (segment_number, timeline_id) = (258, 1)
                   FROM pg_split_walfile_name('000000010000000100000002'));
           ASSERT (SELECT (segment_number, timeline_id) = (1099511627775, 4294967295)
                   FROM pg_split_walfile_name('ffffffffffffffff000000ff'));
           ASSERT pg_wal_lsn_diff('0/2000000', '0/1000000') = 16777216;
         END $$",
    );
    for name in ["00000001000000010000000g", "0000000100000001000000FFzz", "", "+0000001000000010000000A"] {
        let e = s.simple_query(&format!("SELECT * FROM pg_split_walfile_name('{name}')")).unwrap_err();
        assert_eq!((e.sqlstate.code(), e.message.clone()), ("22023", format!("invalid WAL file name \"{name}\"")));
    }
    let e = s.simple_query("SELECT pg_switch_wal()").unwrap_err();
    assert_eq!(e.sqlstate.code(), "0A000");
}
