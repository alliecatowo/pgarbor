//! A RAISE message is a string literal of the routine body, so with `standard_conforming_strings = off`
//! its backslashes are escapes, as in PostgreSQL 18 (`\\` is one backslash, `\041` is `!`).

use crate::support::{execute, seen, session};
use pgarbor::Database;

#[test]
fn raise_message_decodes_backslash_escapes_when_strings_are_not_standard() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut s, "CREATE FUNCTION r() RETURNS void LANGUAGE plpgsql AS $$begin raise exception 'foo\\\\bar\\041baz'; end$$");
    assert_eq!(seen(&mut s, "SELECT r()"), "P0001 foo\\bar!baz");
}
