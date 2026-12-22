//! CONTEXT lines name a PL/pgSQL routine as it was visible when the session compiled it, not when it runs.
//! Every expectation was observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use support::execute;

const RAISE: &str = "LANGUAGE plpgsql AS $$ begin raise exception 'x'; end $$";

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

/// The routine named by the CONTEXT line of the error `sql` raises.
fn named(s: &mut Session, sql: &str) -> String {
    let context = s.simple_query(sql).expect_err(sql).context.expect("a context");
    let name = context.strip_prefix("PL/pgSQL function ").and_then(|c| c.strip_suffix(" line 1 at RAISE"));
    name.unwrap_or_else(|| panic!("unexpected context {context}")).to_string()
}

#[test]
fn a_name_lasts_until_the_routine_changes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    execute(&mut s, &format!("CREATE FUNCTION f() RETURNS int {RAISE}"));
    execute(&mut s, "SET search_path = pg_catalog");
    assert_eq!(named(&mut s, "SELECT public.f()"), "f()");
    // Another session compiles for itself.
    let mut other = session(&db);
    execute(&mut other, "SET search_path = pg_catalog");
    assert_eq!(named(&mut other, "SELECT public.f()"), "public.f()");
    execute(&mut other, "SET search_path = public");
    assert_eq!(named(&mut other, "SELECT f()"), "public.f()");
    execute(&mut s, "ALTER FUNCTION public.f() COST 5");
    assert_eq!(named(&mut s, "SELECT public.f()"), "public.f()");
}

#[test]
fn creating_a_routine_compiles_it_when_bodies_are_checked() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    execute(&mut s, "SET search_path = pg_catalog");
    execute(&mut s, &format!("CREATE FUNCTION public.checked() RETURNS int {RAISE}"));
    execute(&mut s, "SET check_function_bodies = off");
    execute(&mut s, &format!("CREATE FUNCTION public.unchecked() RETURNS int {RAISE}"));
    execute(&mut s, "RESET check_function_bodies");
    execute(&mut s, "SET search_path = public");
    assert_eq!(named(&mut s, "SELECT checked()"), "public.checked()");
    assert_eq!(named(&mut s, "SELECT unchecked()"), "unchecked()");
    execute(&mut s, &format!("CREATE FUNCTION own_path() RETURNS int SET search_path = pg_catalog {RAISE}"));
    assert_eq!(named(&mut s, "SELECT own_path()"), "public.own_path()");
    execute(&mut s, &format!("CREATE PROCEDURE p(int) {RAISE}"));
    execute(&mut s, "SET search_path = pg_catalog");
    assert_eq!(named(&mut s, "CALL public.p(1)"), "p(integer)");
}

#[test]
fn argument_types_and_triggers_have_their_own_names() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    execute(&mut s, &format!("CREATE FUNCTION poly(anyarray) RETURNS int {RAISE}"));
    execute(&mut s, &format!("CREATE FUNCTION trg() RETURNS trigger {RAISE}"));
    for table in ["t1", "t2"] {
        execute(&mut s, &format!("CREATE TABLE {table}(a int)"));
        execute(&mut s, &format!("CREATE TRIGGER a BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION trg()"));
    }
    execute(&mut s, "SET search_path = pg_catalog");
    assert_eq!(named(&mut s, "SELECT public.poly(array[1])"), "poly(anyarray)");
    assert_eq!(named(&mut s, "SELECT public.poly(array['a'])"), "public.poly(anyarray)");
    assert_eq!(named(&mut s, "INSERT INTO public.t1 VALUES (1)"), "public.trg()");
    execute(&mut s, "SET search_path = public");
    assert_eq!(named(&mut s, "INSERT INTO t1 VALUES (1)"), "public.trg()");
    assert_eq!(named(&mut s, "INSERT INTO t2 VALUES (1)"), "trg()");
}
