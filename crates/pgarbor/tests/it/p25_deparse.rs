//! Printing of expressions in stored views (PG `ruleutils`). Expected text is PostgreSQL 18.6.

use crate::support::{execute, rows, session};

use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn xml_arguments_of_unknown_type_stay_unlabeled_in_a_view() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW xv AS SELECT XMLELEMENT(NAME element, XMLATTRIBUTES(1 AS a, 'deuce' AS two), 'content&') AS e");
    let out = rows(&mut s, "SELECT pg_get_viewdef('xv')");
    let Some(Datum::Text(def)) = out.first().and_then(|r| r.first()) else { panic!("no view definition") };
    assert!(def.contains("XMLATTRIBUTES(1 AS a, 'deuce' AS two), 'content&') AS e"), "{def}");
    let out = rows(&mut s, "SELECT XMLELEMENT(NAME element, XMLATTRIBUTES(1 AS a, 'deuce' AS two), 'content&')::text");
    assert_eq!(out, vec![vec![Datum::text("<element a=\"1\" two=\"deuce\">content&amp;</element>")]]);
}
