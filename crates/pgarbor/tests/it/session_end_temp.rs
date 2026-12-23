//! The temporary objects of a session go with it, whatever the session set and whoever else changes the
//! catalog at that time.
use crate::support;
use pgarbor::{Database, SessionOptions};
use support::*;

const LEFT: &str = "SELECT count(*)::text FROM pg_class WHERE relname = 'mine'";

#[test]
fn settings_do_not_keep_temporary_tables() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE mine(a int, b text)");
    s.simple_query("SET default_transaction_read_only = on").expect("setting");
    s.simple_query("SET default_transaction_isolation = serializable").expect("setting");
    drop(s);
    assert_eq!(seen(&mut session(&db, "main"), LEFT), "0");
}

#[test]
fn a_concurrent_catalog_change_does_not_keep_temporary_tables() {
    let db = Database::in_memory().expect("create");
    let mut other = session(&db, "main");
    let ((ready, is_ready), (end, may_end)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    std::thread::scope(|scope| {
        let db = &db;
        let ending = scope.spawn(move || {
            let mut s = session(db, "main");
            execute(&mut s, "CREATE TEMP TABLE mine(a int, b text)");
            ready.send(()).expect("table made");
            may_end.recv().expect("catalog locked");
        });
        is_ready.recv().expect("table made");
        execute(&mut other, "BEGIN");
        execute(&mut other, "CREATE TABLE theirs(a int)");
        end.send(()).expect("catalog locked");
        // The end of the session waits for the catalog, or comes to it after this commit.
        std::thread::sleep(std::time::Duration::from_millis(100));
        execute(&mut other, "COMMIT");
        ending.join().expect("session end");
    });
    assert_eq!(seen(&mut other, LEFT), "0");
}

#[test]
fn temporary_tables_of_another_database_go_too() {
    let db = Database::in_memory().expect("create");
    execute(&mut session(&db, "main"), "CREATE DATABASE elsewhere");
    let connect = || {
        let options = SessionOptions { database: "elsewhere".into(), ..SessionOptions::default() };
        db.session("main", options).expect("connect")
    };
    let mut s = connect();
    execute(&mut s, "CREATE TEMP TABLE mine(a int, b text)");
    assert_eq!(seen(&mut s, LEFT), "1");
    drop(s);
    assert_eq!(seen(&mut connect(), LEFT), "0");
}
