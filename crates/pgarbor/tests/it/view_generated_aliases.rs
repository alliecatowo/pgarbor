//! The alias a printed view gives a second table of one name is made up on every read, from the names of
//! then; one the user wrote stays. Text is PostgreSQL 18.7's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn inner_from(s: &mut Session, view: &str) -> String {
    let out = rows(s, &format!("SELECT pg_get_viewdef('{view}')"));
    let Some(Datum::Text(text)) = out.first().and_then(|r| r.first()) else { panic!("no text") };
    text.split_once("WHERE (EXISTS ( SELECT 1").expect("sub-query").1.trim().replace('\n', " ")
}

#[test]
fn a_made_up_alias_goes_when_a_rename_ends_the_conflict() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for statement in [
        "CREATE SCHEMA other",
        "CREATE TABLE t (a int)",
        "CREATE TABLE other.t (b int)",
        "CREATE VIEW v AS SELECT * FROM other.t WHERE EXISTS (SELECT 1 FROM public.t WHERE other.t.b = t.a)",
        "CREATE VIEW w AS SELECT * FROM other.t WHERE EXISTS (SELECT 1 FROM public.t t_1 WHERE t.b = t_1.a)",
    ] {
        execute(&mut s, statement);
    }
    assert_eq!(inner_from(&mut s, "v"), "FROM t t_1           WHERE (t.b = t_1.a)));");
    execute(&mut s, "ALTER TABLE public.t RENAME TO u");
    assert_eq!(inner_from(&mut s, "v"), "FROM u           WHERE (t.b = u.a)));");
    assert_eq!(inner_from(&mut s, "w"), "FROM u t_1           WHERE (t.b = t_1.a)));");
}
