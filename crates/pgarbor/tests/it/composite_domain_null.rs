//! `IS [NOT] NULL` and `IS [NOT] DISTINCT FROM NULL` on a domain over a composite type are row tests
//! (PG `type_is_rowtype`). Expected text is PostgreSQL 18.6's `pg_get_viewdef`.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let s = session(&db, "main");
    (db, s)
}

fn view_text(s: &mut Session, name: &str) -> String {
    let out = rows(s, &format!("SELECT pg_get_viewdef('{name}'::regclass)"));
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("not a definition: {other:?}"),
    }
}

#[test]
fn null_test_of_a_domain_over_a_composite_is_a_row_test() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TYPE fc AS (x int4)");
    execute(&mut s, "CREATE DOMAIN dfc AS fc");
    execute(&mut s, "CREATE TABLE tc (c fc)");
    execute(&mut s, "CREATE VIEW v4 AS SELECT (c::dfc IS DISTINCT FROM NULL) AS t, (c::dfc IS NULL) AS n FROM tc");
    assert_eq!(
        view_text(&mut s, "v4"),
        " SELECT ((c)::dfc IS DISTINCT FROM NULL) AS t,\n    ((c)::dfc IS NULL) AS n\n   FROM tc;"
    );
}
