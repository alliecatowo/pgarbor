//! What a session remembers between statements. Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

/// SQLSTATE and message of the error `sql` fails with.
fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn is_error(s: &mut Session, sql: &str, state: &str, message: &str) {
    assert_eq!(error(s, sql), (state.to_string(), message.to_string()), "{sql}");
}

#[test]
fn lastval_ends_with_its_sequence_and_needs_a_right_on_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "CREATE SEQUENCE q");
    execute(&mut s, "SELECT nextval('q')");
    execute(&mut s, "SET ROLE reader");
    is_error(&mut s, "SELECT lastval()", "42501", "permission denied for sequence q");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DROP SEQUENCE q");
    is_error(&mut s, "SELECT lastval()", "55000", "lastval is not yet defined in this session");
    execute(&mut s, "ROLLBACK");
    assert_eq!(rows(&mut s, "SELECT lastval()"), [[Datum::Int8(1)]]);
    execute(&mut s, "DROP SEQUENCE q");
    is_error(&mut s, "SELECT lastval()", "55000", "lastval is not yet defined in this session");
}

/// `max_prepared_transactions` is 0: PREPARE TRANSACTION ends the transaction after its last checks and fails.
#[test]
fn a_transaction_cannot_be_prepared() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let disabled = "prepared transactions are disabled";
    execute(&mut s, "BEGIN");
    is_error(&mut s, "PREPARE TRANSACTION 'x'", "55000", disabled);
    // The block is over, unlike after any other error.
    assert_eq!(rows(&mut s, "SELECT 1"), [[Datum::Int4(1)]]);
    execute(&mut s, "BEGIN");
    s.simple_query("SELECT 1/0").expect_err("division");
    assert_eq!(s.simple_query("PREPARE TRANSACTION 'x'").expect("ends the block")[0].result.tag(), "ROLLBACK");

    execute(&mut s, "CREATE TABLE d (a int PRIMARY KEY DEFERRABLE INITIALLY DEFERRED)");
    for (sql, state, message) in [
        ("INSERT INTO d VALUES (1), (1)", "23505", "duplicate key value violates unique constraint \"d_pkey\""),
        ("CREATE TEMP TABLE t (a int)", "0A000", "cannot PREPARE a transaction that has operated on temporary objects"),
        ("CREATE SEQUENCE pg_temp.twophase_seq", "0A000", "cannot PREPARE a transaction that has operated on temporary objects"),
        (
            "CREATE FUNCTION pg_temp.twophase_func() RETURNS void AS $$ SELECT '2pc_func'::text $$ LANGUAGE sql",
            "0A000",
            "cannot PREPARE a transaction that has operated on temporary objects",
        ),
        (
            "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
            "0A000",
            "cannot PREPARE a transaction that has created a cursor WITH HOLD",
        ),
        ("SELECT pg_export_snapshot()", "0A000", "cannot PREPARE a transaction that has exported snapshots"),
        ("LISTEN z", "55000", disabled),
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, sql);
        is_error(&mut s, "PREPARE TRANSACTION 'x'", state, message);
    }
    let missing = "prepared transaction with identifier \"x\" does not exist";
    is_error(&mut s, "COMMIT PREPARED 'x'", "42704", missing);
    is_error(&mut s, "ROLLBACK PREPARED 'x'", "42704", missing);
    execute(&mut s, "BEGIN");
    is_error(&mut s, "COMMIT PREPARED 'x'", "25001", "COMMIT PREPARED cannot run inside a transaction block");
    execute(&mut s, "ROLLBACK");
    // `transaction` is also a possible name of a prepared statement.
    execute(&mut s, "PREPARE transaction AS SELECT 7");
    assert_eq!(rows(&mut s, "EXECUTE transaction"), [[Datum::Int4(7)]]);
    is_error(&mut s, "DO $$BEGIN COMMIT PREPARED 'x'; END$$", "42601", "syntax error at or near \"PREPARED\"");
}

/// LOCK TABLE looks for a transaction block before it looks at its names; several statements in one string are one.
#[test]
fn lock_table_needs_a_block_first() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY)");
    execute(&mut s, "CREATE SEQUENCE q");
    let outside = "LOCK TABLE can only be used in transaction blocks";
    for name in ["t", "t_pkey", "q", "nosuch", "nosuch.t"] {
        is_error(&mut s, &format!("LOCK TABLE {name}"), "25P01", outside);
    }
    let dots = "improper qualified name (too many dotted names): a.b.c.d";
    is_error(&mut s, "LOCK TABLE a.b.c.d", "42601", dots);
    execute(&mut s, "SELECT 1; LOCK TABLE t");
    execute(&mut s, "BEGIN");
    is_error(&mut s, "LOCK TABLE t_pkey", "42809", "cannot lock relation \"t_pkey\"");
    execute(&mut s, "ROLLBACK");
}

/// DECLARE CURSOR is the other way round: the errors of its query come first.
#[test]
fn declare_cursor_analyses_its_query_first() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    is_error(&mut s, "DECLARE c CURSOR FOR SELECT nosuch", "42703", "column \"nosuch\" does not exist");
    let outside = "DECLARE CURSOR can only be used in transaction blocks";
    is_error(&mut s, "DECLARE c CURSOR FOR SELECT 1", "25P01", outside);
    execute(&mut s, "SELECT 1; DECLARE c CURSOR FOR SELECT 5");
}

#[test]
fn channels_keep_the_order_of_listen() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let mut channels = |sql: &str| {
        execute(&mut s, sql);
        let listed = rows(&mut s, "SELECT pg_listening_channels()");
        listed.into_iter().flatten().map(|d| match d {
            Datum::Text(name) => name.to_string(),
            other => format!("{other:?}"),
        }).collect::<Vec<_>>()
    };
    execute_all(&mut channels, &["LISTEN zz", "LISTEN b", "LISTEN a"]);
    assert_eq!(channels("LISTEN zz"), ["zz", "b", "a"]);
    execute_all(&mut channels, &["UNLISTEN b"]);
    assert_eq!(channels("LISTEN b"), ["zz", "a", "b"]);
}

fn execute_all(run: &mut impl FnMut(&str) -> Vec<String>, statements: &[&str]) {
    for sql in statements {
        run(sql);
    }
}

/// EXPLAIN shows the plan of the query of a cursor without declaring it, in or out of a transaction block.
#[test]
fn explain_declare_shows_the_plan_of_the_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    let query = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT row_number() OVER () FROM t WHERE a > 0");
    let declared = rows(&mut s, "EXPLAIN (COSTS OFF) DECLARE c NO SCROLL CURSOR FOR SELECT row_number() OVER () FROM t WHERE a > 0");
    assert_eq!(declared, query);
    is_error(&mut s, "FETCH FROM c", "34000", "cursor \"c\" does not exist");
}

#[test]
fn lock_table_in_a_multi_statement_string_runs_in_the_implicit_block() {
    // PG: a simple query with several statements is one implicit transaction block, so LOCK TABLE is
    // allowed there and its relation check (42809, materialized views cannot be locked) comes first.
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x");
    assert!(s.simple_query("LOCK TABLE t; SELECT 1").is_ok());
    let e = s.simple_query("LOCK TABLE mv; BEGIN; VACUUM t").expect_err("materialized view");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42809", "cannot lock relation \"mv\""));
}
