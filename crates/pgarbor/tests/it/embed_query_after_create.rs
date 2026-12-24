//! Embedded SQL entry points on a table that an autocommit CREATE TABLE has just made (or that an
//! earlier statement changed). Each statement takes its snapshot before it binds or plans, so the
//! catalog and the table are read under that snapshot, as `simple_query` and the extended protocol do.
//! Results are those PostgreSQL 18.7 gives for these statements.

use pgarbor::{Database, FormatCode, MemChannel, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

const INT4: u32 = 23;

fn session() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let s = db.session("main", SessionOptions::default()).expect("session");
    (db, s)
}

fn rows_of(result: StatementResult) -> Vec<Vec<Datum>> {
    match result {
        StatementResult::Rows { rows, .. } => rows,
        other => panic!("expected rows: {other:?}"),
    }
}

fn sqlstate_of(err: pgarbor_common::PgError) -> String {
    err.sqlstate.code().to_string()
}

// ---- Session::query -------------------------------------------------------------------------

#[test]
fn query_without_params_sees_table_created_by_autocommit_ddl() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create table");
    let rows = rows_of(s.query("SELECT a FROM t", &[]).expect("select after create"));
    assert!(rows.is_empty());
}

#[test]
fn query_with_params_sees_table_created_by_autocommit_ddl() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create table");
    let rows = rows_of(s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(1)]).expect("select after create"));
    assert!(rows.is_empty());
}

#[test]
fn query_insert_then_select_after_create() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create table");
    s.query("INSERT INTO t VALUES ($1)", &[Datum::Int4(7)]).expect("insert");
    let rows = rows_of(s.query("SELECT a FROM t", &[]).expect("select"));
    assert_eq!(rows, vec![vec![Datum::Int4(7)]]);
}

#[test]
fn query_select_with_no_table_still_works() {
    let (_db, mut s) = session();
    let rows = rows_of(s.query("SELECT $1::int + 1", &[Datum::Int4(1)]).expect("select"));
    assert_eq!(rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn query_table_with_primary_key_serial_and_generated_column() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE s(id serial primary key, a int, b int generated always as (a * 2) stored)")
        .expect("create table");
    let rows = rows_of(s.query("INSERT INTO s(a) VALUES ($1) RETURNING id, b", &[Datum::Int4(5)]).expect("insert"));
    assert_eq!(rows, vec![vec![Datum::Int4(1), Datum::Int4(10)]]);
    let rows = rows_of(s.query("SELECT id, b FROM s WHERE a = $1", &[Datum::Int4(5)]).expect("select"));
    assert_eq!(rows, vec![vec![Datum::Int4(1), Datum::Int4(10)]]);
}

#[test]
fn query_reads_view_created_by_autocommit_ddl() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (1), (2); CREATE VIEW v AS SELECT a FROM t WHERE a > 0")
        .expect("setup");
    let rows = rows_of(s.query("SELECT a FROM v WHERE a > $1 ORDER BY a", &[Datum::Int4(1)]).expect("select view"));
    assert_eq!(rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn query_after_alter_index_and_drop() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create");
    s.simple_query("INSERT INTO t VALUES (3)").expect("insert");
    s.simple_query("ALTER TABLE t ADD COLUMN b text DEFAULT 'x'").expect("alter");
    s.simple_query("CREATE INDEX ON t(a)").expect("index");
    let rows = rows_of(s.query("SELECT a, b FROM t WHERE a = $1", &[Datum::Int4(3)]).expect("select"));
    assert_eq!(rows, vec![vec![Datum::Int4(3), Datum::Text("x".into())]]);
    s.simple_query("DROP TABLE t").expect("drop");
    let e = s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(3)]).expect_err("dropped");
    assert_eq!(sqlstate_of(e), "42P01");
}

#[test]
fn query_after_error_in_autocommit_statement() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create");
    let e = s.query("SELECT a FROM missing WHERE a = $1", &[Datum::Int4(1)]).expect_err("no table");
    assert_eq!(sqlstate_of(e), "42P01");
    let rows = rows_of(s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(1)]).expect("select after error"));
    assert!(rows.is_empty());
}

#[test]
fn query_in_explicit_transaction_after_create() {
    let (_db, mut s) = session();
    s.simple_query("BEGIN").expect("begin");
    s.simple_query("CREATE TABLE t(a int)").expect("create in block");
    s.query("INSERT INTO t VALUES ($1)", &[Datum::Int4(4)]).expect("insert");
    let rows = rows_of(s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(4)]).expect("select in block"));
    assert_eq!(rows, vec![vec![Datum::Int4(4)]]);
    s.simple_query("COMMIT").expect("commit");
}

#[test]
fn query_in_block_after_error_is_refused_until_rollback() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create");
    s.simple_query("BEGIN").expect("begin");
    let e = s.query("SELECT a FROM missing", &[]).expect_err("no table");
    assert_eq!(sqlstate_of(e), "42P01");
    let e = s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(1)]).expect_err("failed block");
    assert_eq!(sqlstate_of(e), "25P02");
    s.simple_query("ROLLBACK").expect("rollback");
    let rows = rows_of(s.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(1)]).expect("after rollback"));
    assert!(rows.is_empty());
}

#[test]
fn query_in_second_session_sees_table_created_by_first() {
    let db = Database::in_memory().expect("create");
    let mut first = db.session("main", SessionOptions::default()).expect("session");
    let mut second = db.session("main", SessionOptions::default()).expect("session");
    first.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (9)").expect("create");
    let rows = rows_of(second.query("SELECT a FROM t WHERE a = $1", &[Datum::Int4(9)]).expect("second session"));
    assert_eq!(rows, vec![vec![Datum::Int4(9)]]);
}

// ---- Session::prepare + execute_prepared ----------------------------------------------------

#[test]
fn prepare_then_execute_prepared_after_create() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (7)").expect("setup");
    let desc = s.prepare("p", "SELECT a FROM t WHERE a = $1", &[INT4]).expect("prepare");
    assert_eq!(desc.param_oids, vec![INT4]);
    let rows = rows_of(s.execute_prepared("p", &[Datum::Int4(7)]).expect("execute"));
    assert_eq!(rows, vec![vec![Datum::Int4(7)]]);
}

#[test]
fn execute_prepared_sees_alter_after_prepare() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (7)").expect("setup");
    s.prepare("p", "SELECT a FROM t WHERE a = $1", &[INT4]).expect("prepare");
    s.simple_query("ALTER TABLE t ADD COLUMN b int DEFAULT 5").expect("alter");
    let rows = rows_of(s.execute_prepared("p", &[Datum::Int4(7)]).expect("execute after alter"));
    assert_eq!(rows, vec![vec![Datum::Int4(7)]]);
}

// ---- extended protocol entry points (parse, bind, execute) ---------------------------------

#[test]
fn extended_parse_bind_execute_after_create() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (8)").expect("setup");
    s.parse("", "SELECT a FROM t WHERE a = $1", &[INT4]).expect("parse");
    s.bind("", "", &[FormatCode::Text], &[Some(b"8".to_vec())], &[]).expect("bind");
    let out = s.execute("", 0).expect("execute");
    assert_eq!(out.rows, vec![vec![Some(b"8".to_vec())]]);
}

// ---- simple protocol and COPY (the other SQL entry points) ----------------------------------

#[test]
fn simple_query_streaming_after_create() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int); INSERT INTO t VALUES (5)").expect("setup");
    let mut seen = Vec::new();
    s.simple_query_streaming("SELECT a FROM t", |_, out| {
        seen.push(out.result.rows().to_vec());
        Ok(())
    })
    .into_result()
    .expect("streaming select");
    assert_eq!(seen, vec![vec![vec![Datum::Int4(5)]]]);
}

#[test]
fn copy_from_stdin_after_create() {
    let (_db, mut s) = session();
    s.simple_query("CREATE TABLE t(a int)").expect("create");
    s.set_copy_channel(Some(Box::new(MemChannel { input: Some(b"1\n2\n".to_vec()), output: Vec::new() })));
    let out = s.simple_query("COPY t FROM STDIN").expect("copy");
    assert_eq!(out[0].result.tag(), "COPY 2");
    let rows = rows_of(s.query("SELECT a FROM t WHERE a > $1 ORDER BY a", &[Datum::Int4(0)]).expect("select"));
    assert_eq!(rows, vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
}
