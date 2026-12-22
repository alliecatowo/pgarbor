use crate::support::{rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = session(&db, "main");
    (db, s)
}

#[test]
fn is_json_is_a_complete_predicate_for_what_follows_it() {
    let (_db, mut s) = setup();
    let t = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT '{}' IS JSON::text, '1' IS NOT JSON::int, '1' IS JSON AND false, '1' IS JSON = false, '1' IS JSON IS TRUE"),
        vec![vec![t("true"), Datum::Int4(0), Datum::Bool(false), Datum::Bool(false), Datum::Bool(true)]]
    );
}
