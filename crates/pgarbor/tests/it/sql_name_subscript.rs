//! `name[i]` and polymorphic catalog columns in CASE, which pg_dump uses. Expected values and
//! errors were observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn name_subscripts_and_anyarray_case() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let got = rows(&mut s, "SELECT typname[0]::text, typname[1]::text, typname[63]::text, typname[64]::text, typname[-1]::text FROM pg_type WHERE typname = 'bool'");
    let text = |t: &str| Datum::Text(t.into());
    assert_eq!(got, vec![vec![text("b"), text("o"), text(""), Datum::Null, Datum::Null]]);
    let null = vec![vec![Datum::Null]];
    assert_eq!(rows(&mut s, "SELECT CASE WHEN true THEN attmissingval ELSE NULL END FROM pg_attribute LIMIT 1"), null);
    let err = s.simple_query("SELECT CASE WHEN true THEN attmissingval ELSE '{1}' END FROM pg_attribute").expect_err("literal");
    assert_eq!(err.message, "cannot accept a value of type anyarray");
}
