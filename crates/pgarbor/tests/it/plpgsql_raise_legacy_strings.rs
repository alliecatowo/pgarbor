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

/// The setting holds for a statement that builds its catalog afresh, as one does after another session
/// has changed it.
#[test]
fn raise_message_follows_the_setting_after_another_session_changes_the_catalog() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION r() RETURNS void LANGUAGE plpgsql AS $$begin raise exception 'foo\\\\bar\\041baz'; end$$");
    execute(&mut s, "SET standard_conforming_strings = off");
    execute(&mut session(&db, "main"), "CREATE TABLE elsewhere (a int)");
    assert_eq!(seen(&mut s, "SELECT r()"), "P0001 foo\\bar!baz");
}
