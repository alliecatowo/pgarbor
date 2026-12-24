//! A CHECK constraint's printed text uses the session's DateStyle, as `pg_get_constraintdef` does in PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn check_constraint_text_follows_the_session_datestyle() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET DateStyle = 'Postgres, MDY'");
    execute(&mut s, "CREATE TABLE t (d date, CHECK (d >= '01-01-2009'::date))");
    let def = |s: &mut _| -> String {
        match rows(s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass")
            .first()
            .and_then(|r| r.first())
        {
            Some(Datum::Text(t)) => t.trim().to_string(),
            _ => String::new(),
        }
    };
    assert_eq!(def(&mut s), "CHECK ((d >= '01-01-2009'::date))");
    execute(&mut s, "SET DateStyle = 'ISO, MDY'");
    assert_eq!(def(&mut s), "CHECK ((d >= '2009-01-01'::date))");
}
