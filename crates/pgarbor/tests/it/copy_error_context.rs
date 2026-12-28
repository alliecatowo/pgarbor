//! COPY FROM error context for index conflicts: PostgreSQL shows the line text only for a row that goes
//! in alone (a BEFORE row INSERT trigger, a volatile default other than nextval, a volatile WHERE).
//! Outcomes are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, MemChannel, Session};
use support::{execute, session};

/// Run `COPY t FROM STDIN` with `input` and return the context of the error it raises.
fn copy_context(s: &mut Session, sql: &str, input: &str) -> Option<String> {
    s.set_copy_channel(Some(Box::new(MemChannel { input: Some(input.as_bytes().to_vec()), output: Vec::new() })));
    match s.simple_query(sql) {
        Ok(_) => None,
        Err(e) => e.context.clone(),
    }
}

#[test]
fn index_conflict_context_names_the_line_only_in_single_row_inserts() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE plain (id int PRIMARY KEY, v text)");
    execute(&mut s, "CREATE SEQUENCE sq");
    execute(&mut s, "CREATE TABLE seqd (id int PRIMARY KEY, v text, n int DEFAULT nextval('sq'))");
    execute(&mut s, "CREATE TABLE voldef (id int PRIMARY KEY, v text, r int DEFAULT (random() * 0)::int)");
    let rows = "1\tx\n2\ty\n1\tz\n";
    assert_eq!(copy_context(&mut s, "COPY plain FROM STDIN", rows).as_deref(), Some("COPY plain, line 3"));
    assert_eq!(copy_context(&mut s, "COPY seqd (id, v) FROM STDIN", rows).as_deref(), Some("COPY seqd, line 3"));
    assert_eq!(copy_context(&mut s, "COPY voldef (id, v) FROM STDIN", "1\tx\n1\tz\n").as_deref(), Some("COPY voldef, line 2: \"1\tz\""));
    assert_eq!(copy_context(&mut s, "COPY plain FROM STDIN WHERE random() > -1", "1\tx\n1\tz\n").as_deref(), Some("COPY plain, line 2: \"1\tz\""));
}
