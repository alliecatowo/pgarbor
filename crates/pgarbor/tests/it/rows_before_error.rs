//! A query that fails after some rows has already sent them (PostgreSQL hands each row to the client
//! as it is produced). Row counts and errors are PostgreSQL 18.6's (oracle, single-row mode).

use std::cell::RefCell;
use std::rc::Rc;

use pgarbor::row_stream::{RowBatch, RowSink};
use pgarbor::{Database, SessionOptions, SimpleQueryOutput};

#[derive(Default)]
struct Collect {
    headers: usize,
    rows: usize,
}

impl RowSink for Collect {
    fn send(&mut self, batch: RowBatch<'_>) -> pgarbor::Result<()> {
        self.headers += usize::from(batch.header.is_some());
        self.rows += batch.rows.len();
        Ok(())
    }
}

fn run(sql: &str) -> (usize, usize, SimpleQueryOutput) {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let sink = Rc::new(RefCell::new(Collect::default()));
    s.set_row_sink(Some(sink.clone()));
    let out = s.simple_query_raw(sql);
    let got = sink.borrow();
    (got.headers, got.rows, out)
}

fn sqlstate(out: &SimpleQueryOutput) -> Option<String> {
    out.error.as_ref().map(|e| e.sqlstate.to_string())
}

#[test]
fn rows_before_the_error_are_sent() {
    for (sql, rows) in [
        ("select 1/(10-i) from generate_series(1,20) i", 9),
        ("select 1/(600-i) from generate_series(1,700) i", 599),
    ] {
        let (headers, sent, out) = run(sql);
        assert_eq!((headers, sent), (1, rows), "{sql}");
        assert_eq!(sqlstate(&out).as_deref(), Some("22012"), "{sql}");
    }
}

#[test]
fn a_long_result_is_sent_in_batches_and_counted_once() {
    let (headers, sent, out) = run("select * from generate_series(1,1000)");
    assert_eq!((headers, sent), (1, 1000));
    assert_eq!(sqlstate(&out), None);
}

#[test]
fn a_short_result_and_returning_are_returned_whole() {
    let (headers, sent, _) = run("select * from generate_series(1,5)");
    assert_eq!((headers, sent), (0, 0));
    let (headers, sent, out) = run("create table t(a int); insert into t select generate_series(1,1000) returning 1/(a-900)");
    assert_eq!((headers, sent), (0, 0));
    assert_eq!(sqlstate(&out).as_deref(), Some("22012"));
}

/// SQL EXECUTE is a utility that returns tuples (`PORTAL_UTIL_SELECT`): it runs to its end before
/// anything is sent.
#[test]
fn execute_sends_nothing_before_its_error() {
    let (headers, sent, out) = run("prepare p as select 1/(600-i) from generate_series(1,700) i; execute p");
    assert_eq!((headers, sent), (0, 0));
    assert_eq!(sqlstate(&out).as_deref(), Some("22012"));
}
