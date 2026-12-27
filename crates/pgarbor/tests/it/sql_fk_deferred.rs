//! Foreign-key checks run at statement end, or at COMMIT when deferred.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup(fk_options: &str) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (id int4 PRIMARY KEY)");
    execute(&mut s, &format!("CREATE TABLE c (pid int4 CONSTRAINT c_fk REFERENCES p {fk_options})"));
    (db, s)
}

fn sqlstate(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

fn count(s: &mut Session, table: &str) -> usize {
    rows(s, &format!("SELECT 1 FROM {table}")).len()
}

#[test]
fn a_modifying_cte_is_checked_with_the_whole_statement() {
    let (_db, mut s) = setup("");
    execute(&mut s, "WITH x AS (INSERT INTO c VALUES (1)) INSERT INTO p VALUES (1)");
    assert_eq!(sqlstate(&mut s, "WITH x AS (INSERT INTO c VALUES (2)) INSERT INTO p VALUES (3)"), "23503");
    assert_eq!((count(&mut s, "p"), count(&mut s, "c")), (1, 1));
}

#[test]
fn rollback_to_savepoint_drops_the_checks_queued_after_it() {
    let (_db, mut s) = setup("DEFERRABLE INITIALLY DEFERRED");
    for sql in ["BEGIN", "SAVEPOINT a", "INSERT INTO c VALUES (1)", "ROLLBACK TO a", "COMMIT"] {
        execute(&mut s, sql);
    }
    for sql in ["BEGIN", "INSERT INTO c VALUES (1)"] {
        execute(&mut s, sql);
    }
    assert_eq!(sqlstate(&mut s, "COMMIT"), "23503");
    assert_eq!(count(&mut s, "c"), 0);
    // Autocommit checks a deferred key too.
    assert_eq!(sqlstate(&mut s, "INSERT INTO c VALUES (1)"), "23503");
}

#[test]
fn a_row_deleted_before_commit_needs_no_parent() {
    let (_db, mut s) = setup("DEFERRABLE INITIALLY DEFERRED");
    for sql in ["BEGIN", "INSERT INTO c VALUES (1)", "DELETE FROM c", "COMMIT"] {
        execute(&mut s, sql);
    }
}

#[test]
fn catching_an_error_keeps_the_calling_statements_checks() {
    let (_db, mut s) = setup("");
    execute(&mut s, "INSERT INTO p VALUES (2)");
    execute(
        &mut s,
        "CREATE FUNCTION guard() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF new.pid = 2 THEN BEGIN PERFORM 1/0; EXCEPTION WHEN division_by_zero THEN NULL; END; END IF; \
         RETURN new; END $$",
    );
    execute(&mut s, "CREATE TRIGGER g BEFORE INSERT ON c FOR EACH ROW EXECUTE FUNCTION guard()");
    assert_eq!(sqlstate(&mut s, "INSERT INTO c VALUES (1), (2)"), "23503");
    assert_eq!(count(&mut s, "c"), 0);
}

#[test]
fn referential_actions_recompute_stored_generated_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE k (id int4 PRIMARY KEY)");
    execute(s, "CREATE TABLE t (r int4 REFERENCES k ON UPDATE CASCADE ON DELETE SET NULL, g int4 GENERATED ALWAYS AS (r * 10) STORED UNIQUE)");
    execute(s, "INSERT INTO k VALUES (1)");
    execute(s, "INSERT INTO t VALUES (1)");
    execute(s, "UPDATE k SET id = 2");
    assert_eq!(rows(s, "SELECT r, g FROM t"), [[Datum::Int4(2), Datum::Int4(20)]]);
    execute(s, "SET enable_seqscan = off");
    assert_eq!(rows(s, "SELECT r FROM t WHERE g = 20"), [[Datum::Int4(2)]]);
    execute(s, "DELETE FROM k");
    assert_eq!(rows(s, "SELECT r, g FROM t"), [[Datum::Null, Datum::Null]]);
}
