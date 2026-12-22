//! Type input and output behavior; expectations are PostgreSQL 18.6's.

use pgarbor::{Database, SessionOptions};

fn run(sql: &str) {
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    session.simple_query(sql).unwrap();
}

#[test]
fn regproc_qualifies_an_overloaded_name() {
    run("DO $$ BEGIN
           ASSERT 'abs(integer)'::regprocedure::regproc::text = 'pg_catalog.abs';
           ASSERT 'int4in'::regproc::text = 'int4in';
         END $$");
}

#[test]
fn the_statement_clock_has_microsecond_resolution() {
    // Twenty transactions that all start on a whole millisecond would mean a truncated clock.
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    let whole = "DO $$ BEGIN ASSERT extract(microseconds from now())::bigint % 1000 <> 0; END $$";
    assert!((0..20).any(|_| session.simple_query(whole).is_ok()));
}
