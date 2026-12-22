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
