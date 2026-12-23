//! `PREPARE TRANSACTION`, `COMMIT PREPARED` and `ROLLBACK PREPARED`. The behavior is PostgreSQL 18.6's with
//! `max_prepared_transactions > 0`.
use crate::support;
use pgarbor::{Database, OpenOptions};
use pgarbor_fault::{FaultPlan, FaultVfs};
use pgarbor_types::Datum;
use std::sync::Arc;
use support::*;

const PATH: &str = "/two-phase.pga";

fn options(vfs: &FaultVfs) -> OpenOptions {
    OpenOptions { vfs: Some(Arc::new(vfs.clone())), max_prepared_transactions: 2, ..OpenOptions::default() }
}

fn pairs(s: &mut pgarbor::Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT id, v FROM p ORDER BY id")
}

fn pair(id: i32, v: i32) -> Vec<Datum> {
    vec![Datum::Int4(id), Datum::Int4(v)]
}

fn refused(s: &mut pgarbor::Session, sql: &str, sqlstate: &[u8; 5]) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!(&error.sqlstate.0, sqlstate, "{sql}: {}", error.message);
}

#[test]
fn a_prepared_transaction_keeps_its_writes_and_locks_over_a_crash() {
    let vfs = FaultVfs::new(FaultPlan::none(1));
    let db = Database::create(PATH, options(&vfs)).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(id serial PRIMARY KEY, v int UNIQUE)");
    execute(&mut s, "INSERT INTO p(v) VALUES (1), (2)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO p(v) VALUES (10)");
    execute(&mut s, "UPDATE p SET v = 20 WHERE id = 2");
    execute(&mut s, "SAVEPOINT a");
    execute(&mut s, "DELETE FROM p WHERE id = 1");
    execute(&mut s, "ROLLBACK TO a");
    execute(&mut s, "PREPARE TRANSACTION 'first'");
    let before = vec![pair(1, 1), pair(2, 2)];
    assert_eq!(pairs(&mut s), before);

    // As after a kill: nothing was closed.
    let image = vfs.live_image().expect("image");
    let vfs = FaultVfs::from_image(&image, FaultPlan::none(1));
    let db = Database::open(PATH, options(&vfs)).expect("reopen");
    let mut s = session(&db, "main");
    assert_eq!(pairs(&mut s), before);
    execute(&mut s, "SET lock_timeout = '50ms'");
    refused(&mut s, "UPDATE p SET v = 99 WHERE id = 2", b"55P03");
    refused(&mut s, "INSERT INTO p(v) VALUES (10)", b"55P03");
    refused(&mut s, "DROP TABLE p", b"55P03");
    // A new row takes neither the key nor the place of the prepared one.
    execute(&mut s, "INSERT INTO p(id, v) VALUES (DEFAULT, 30)");
    execute(&mut s, "COMMIT PREPARED 'first'");
    let after = rows(&mut s, "SELECT v FROM p ORDER BY v");
    assert_eq!(after, [1, 10, 20, 30].map(|v| vec![Datum::Int4(v)]).to_vec());
    refused(&mut s, "COMMIT PREPARED 'first'", b"42704");
}

#[test]
fn rollback_prepared_and_the_limits() {
    let vfs = FaultVfs::new(FaultPlan::none(2));
    let db = Database::create(PATH, options(&vfs)).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(id int PRIMARY KEY, v int)");
    for gid in ["a", "b"] {
        execute(&mut s, "BEGIN");
        execute(&mut s, &format!("INSERT INTO p VALUES (ascii('{gid}'), 0)"));
        execute(&mut s, &format!("PREPARE TRANSACTION '{gid}'"));
    }
    for (gid, sqlstate) in [("a", b"42710"), ("c", b"53200")] {
        execute(&mut s, "BEGIN");
        refused(&mut s, &format!("PREPARE TRANSACTION '{gid}'"), sqlstate);
    }
    execute(&mut s, "ROLLBACK PREPARED 'a'");
    execute(&mut s, "COMMIT PREPARED 'b'");
    assert_eq!(pairs(&mut s), vec![pair(98, 0)]);
    execute(&mut s, "INSERT INTO p VALUES (97, 1)");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_prepared_xacts"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn a_prepared_serializable_transaction_is_protected_after_a_crash() {
    let vfs = FaultVfs::new(FaultPlan::none(1));
    let db = Database::create(PATH, options(&vfs)).expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE d(id int PRIMARY KEY, oncall bool)");
    execute(&mut s, "INSERT INTO d VALUES (1, true), (2, true)");
    execute(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    execute(&mut s, "SELECT count(*) FROM d WHERE oncall");
    execute(&mut s, "UPDATE d SET oncall = false WHERE id = 1");
    execute(&mut s, "PREPARE TRANSACTION 's1'");

    let image = vfs.live_image().expect("image");
    let vfs = FaultVfs::from_image(&image, FaultPlan::none(1));
    let db = Database::open(PATH, options(&vfs)).expect("reopen");
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    // PG 18.6 recovers the transaction with a conflict out: reading what it wrote fails.
    refused(&mut s, "SELECT count(*) FROM d WHERE oncall", b"40001");
    execute(&mut s, "ROLLBACK");
    execute(&mut s, "COMMIT PREPARED 's1'");
    assert_eq!(rows(&mut s, "SELECT id FROM d WHERE oncall"), vec![vec![Datum::Int4(2)]]);
}
