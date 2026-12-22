//! `pgarbor_create_branch()` and friends: administering branches from plain SQL.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn ids(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT id FROM t ORDER BY id")
}

fn want(values: &[i32]) -> Vec<Vec<Datum>> {
    values.iter().map(|v| vec![Datum::Int4(*v)]).collect()
}

fn names(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT name FROM pgarbor_branches()")
}

fn text_rows(values: &[&str]) -> Vec<Vec<Datum>> {
    values.iter().map(|v| vec![Datum::Text((*v).into())]).collect()
}

fn fails(s: &mut Session, sql: &str, state: &str, message: &str) {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (state, message), "{sql}");
}

#[test]
fn create_snapshot_reset_rename_delete_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pgarbor-branch-admin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("db.pgarbor");
    {
        let db = Database::open_or_create(&path, OpenOptions::default()).expect("create");
        let mut main = session(&db, "main");
        execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY)");
        execute(&mut main, "INSERT INTO t VALUES (1)");
        assert_eq!(rows(&mut main, "SELECT pgarbor_create_branch('dev')"), text_rows(&["dev"]));
        execute(&mut main, "SELECT pgarbor_create_snapshot('dev', 'one')");
        let mut dev = session(&db, "dev");
        execute(&mut dev, "INSERT INTO t VALUES (2)");
        drop(dev);
        execute(&mut main, "SELECT pgarbor_create_branch('two', 'dev')");
        execute(&mut main, "SELECT pgarbor_create_branch('old', 'dev', 'one')");
        assert_eq!(ids(&mut session(&db, "two")), want(&[1, 2]));
        assert_eq!(ids(&mut session(&db, "old")), want(&[1]));

        execute(&mut main, "SELECT pgarbor_reset_branch_to_snapshot('dev', 'one')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1]));
        execute(&mut main, "SELECT pgarbor_reset_branch('dev', 'two')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1, 2]));
        execute(&mut main, "SELECT pgarbor_reset_branch('dev')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1]));

        assert_eq!(rows(&mut main, "SELECT pgarbor_rename_branch('two', 'kept')"), text_rows(&["kept"]));
        execute(&mut main, "SELECT pgarbor_delete_branch('old')");
        assert_eq!(names(&mut main), text_rows(&["dev", "kept", "main"]));
        // NULL is a no-op, as for any strict function.
        execute(&mut main, "SELECT pgarbor_delete_branch(NULL)");
    }
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    assert_eq!(names(&mut session(&db, "main")), text_rows(&["dev", "kept", "main"]));
    assert_eq!(ids(&mut session(&db, "kept")), want(&[1, 2]));
    drop(db);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn refusals_leave_every_branch_alone() {
    let db = Database::in_memory().expect("create");
    let mut main = session(&db, "main");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev = session(&db, "dev");

    for sql in ["SELECT pgarbor_delete_branch('dev')", "SELECT pgarbor_reset_branch('dev')"] {
        let verb = if sql.contains("delete") { "delete" } else { "reset" };
        fails(&mut dev, sql, "55006", &format!("cannot {verb} the current branch \"dev\""));
    }
    // Another session is connected to it.
    assert_eq!(main.simple_query("SELECT pgarbor_delete_branch('dev')").expect_err("busy").sqlstate.code(), "55006");
    assert_eq!(main.simple_query("SELECT pgarbor_reset_branch('dev')").expect_err("busy").sqlstate.code(), "55006");

    let block = "CREATE BRANCH cannot run inside a transaction block";
    execute(&mut main, "BEGIN");
    fails(&mut main, "SELECT pgarbor_create_branch('no')", "25001", block);
    execute(&mut main, "ROLLBACK");
    fails(&mut main, "SELECT 1; SELECT pgarbor_create_branch('no')", "25001", block);
    execute(&mut main, "SET default_transaction_read_only = on");
    fails(
        &mut main,
        "SELECT pgarbor_create_branch('no')",
        "25006",
        "cannot execute CREATE BRANCH in a read-only transaction",
    );
    execute(&mut main, "RESET default_transaction_read_only");

    execute(&mut main, "CREATE ROLE plain");
    execute(&mut main, "SET ROLE plain");
    for function in ["create_branch('no')", "delete_branch('dev')", "create_snapshot('dev', 'no')"] {
        let name = function.split('(').next().expect("name");
        fails(
            &mut main,
            &format!("SELECT pgarbor_{function}"),
            "42501",
            &format!("permission denied for function pgarbor_{name}"),
        );
    }
    execute(&mut main, "RESET ROLE");
    assert_eq!(names(&mut main), text_rows(&["dev", "main"]));

    // The owner of the current database may.
    execute(&mut main, "ALTER DATABASE postgres OWNER TO plain");
    execute(&mut main, "SET ROLE plain");
    execute(&mut main, "SELECT pgarbor_create_branch('mine')");
    assert_eq!(names(&mut main), text_rows(&["dev", "main", "mine"]));
}
