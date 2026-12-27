//! CREATE DATABASE / DROP DATABASE: each database is its own tree inside a branch.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn state(s: &mut Session, sql: &str) -> &'static str {
    let error = s.simple_query(sql).expect_err(sql);
    match error.sqlstate.code() {
        "42P04" => "42P04",
        "3D000" => "3D000",
        "42501" => "42501",
        "25001" => "25001",
        other => panic!("{sql}: unexpected {other} {}", error.message),
    }
}

fn connect(db: &Database, branch: &str, name: &str) -> Session {
    let opts = SessionOptions { database: name.to_string(), ..SessionOptions::default() };
    db.connect(Some(branch), opts).expect("connect")
}

fn count(s: &mut Session, name: &str) -> Vec<Vec<Datum>> {
    rows(s, &format!("SELECT count(*) FROM pg_database WHERE datname = '{name}'"))
}

#[test]
fn create_copy_branch_and_drop() {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE DATABASE appdb");
    assert_eq!(count(&mut main, "appdb"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(state(&mut main, "CREATE DATABASE appdb"), "42P04");
    assert_eq!(state(&mut main, "CREATE DATABASE other TEMPLATE nosuch"), "3D000");
    execute(&mut main, "CREATE ROLE nobody");
    execute(&mut main, "SET ROLE nobody");
    assert_eq!(state(&mut main, "CREATE DATABASE other"), "42501");
    execute(&mut main, "RESET ROLE");
    execute(&mut main, "BEGIN");
    assert_eq!(state(&mut main, "CREATE DATABASE other"), "25001");
    execute(&mut main, "ROLLBACK");

    let mut app = connect(&db, "main", "appdb");
    execute(&mut app, "CREATE TABLE t(id serial PRIMARY KEY)");
    execute(&mut app, "INSERT INTO t DEFAULT VALUES");
    drop(app);
    execute(&mut main, "CREATE DATABASE copied TEMPLATE appdb");
    let mut copied = connect(&db, "main", "copied");
    execute(&mut copied, "INSERT INTO t DEFAULT VALUES");
    assert_eq!(rows(&mut copied, "SELECT id FROM t ORDER BY id").len(), 2);
    drop(copied);

    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev = session(&db, "dev");
    assert_eq!(count(&mut dev, "appdb"), vec![vec![Datum::Int8(1)]]);
    execute(&mut dev, "DROP DATABASE appdb");
    assert_eq!(count(&mut dev, "appdb"), vec![vec![Datum::Int8(0)]]);
    let mut parent = connect(&db, "main", "appdb");
    assert_eq!(rows(&mut parent, "SELECT id FROM t").len(), 1);
}

#[test]
fn connecting_warns_about_a_changed_collation_version() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE old TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'und' LOCALE 'C.UTF-8' COLLATION_VERSION '1'");
    let mut old = connect(&db, "main", "old");
    let notices = old.take_notices();
    let messages: Vec<&str> = notices.iter().map(|n| n.message.as_str()).collect();
    assert_eq!(messages, ["database \"old\" has a collation version mismatch"]);
    assert_eq!(notices[0].sqlstate, pgarbor_common::SqlState::WARNING);
}

#[test]
fn partition_bounds_follow_an_icu_default_collation() {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE DATABASE icu TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'und' LOCALE 'C.UTF-8'");
    let mut s = connect(&db, "main", "icu");
    execute(&mut s, "CREATE TABLE p (a text) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM ('a') TO ('b')");
    // 'A' sorts between 'a' and 'b' under ICU, and before both by code point.
    execute(&mut s, "INSERT INTO p VALUES ('A')");
    assert_eq!(rows(&mut s, "SELECT tableoid::regclass::text FROM p"), vec![vec![Datum::Text("p1".into())]]);
}

#[test]
fn forced_drop_needs_the_right_to_terminate_every_session() {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE owner_role CREATEDB");
    execute(&mut main, "SET ROLE owner_role");
    execute(&mut main, "CREATE DATABASE owned");
    // The connected session belongs to a superuser.
    let mut other = connect(&db, "main", "owned");
    assert_eq!(state(&mut main, "DROP DATABASE owned WITH (FORCE)"), "42501");
    // Nothing was signalled or dropped.
    assert_eq!(rows(&mut other, "SELECT 1").len(), 1);
    assert_eq!(count(&mut main, "owned"), vec![vec![Datum::Int8(1)]]);
    execute(&mut main, "RESET ROLE");
    execute(&mut main, "DROP DATABASE owned WITH (FORCE)");
    assert_eq!(count(&mut main, "owned"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn forced_drop_knows_a_superuser_session_after_its_role_is_renamed() {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE admin SUPERUSER LOGIN");
    execute(&mut main, "CREATE ROLE owner_role CREATEDB");
    execute(&mut main, "GRANT pg_signal_backend TO owner_role");
    execute(&mut main, "SET ROLE owner_role");
    execute(&mut main, "CREATE DATABASE owned");
    execute(&mut main, "RESET ROLE");
    let opts = SessionOptions { user: "admin".into(), database: "owned".into(), ..SessionOptions::default() };
    let mut other = db.connect(Some("main"), opts).expect("connect");
    execute(&mut main, "ALTER ROLE admin RENAME TO renamed");
    execute(&mut main, "SET ROLE owner_role");
    assert_eq!(state(&mut main, "DROP DATABASE owned WITH (FORCE)"), "42501");
    assert_eq!(rows(&mut other, "SELECT 1").len(), 1);
}
