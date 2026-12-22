//! Event trigger firing and administration; expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, rows, session};

/// The `(event, tag)` pairs logged since the last call.
fn fired(s: &mut Session) -> Vec<String> {
    let out = rows(s, "SELECT e || ':' || t FROM log ORDER BY n").iter().map(|r| format!("{:?}", r[0])).collect();
    execute(s, "DELETE FROM log");
    out
}

fn expect(s: &mut Session, sql: &str, events: &[&str]) {
    execute(s, sql);
    let want: Vec<String> = events.iter().map(|e| format!("Text({e:?})")).collect();
    assert_eq!(fired(s), want, "{sql}");
}

fn fails(s: &mut Session, sql: &str, message: &str) {
    let Err(error) = s.simple_query(sql) else { panic!("{sql} succeeded") };
    assert_eq!(error.message, message, "{sql}");
}

#[test]
fn event_triggers_fire_filter_and_administer() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log(n serial, e text, t text)");
    execute(&mut s, "CREATE FUNCTION lg() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(e, t) VALUES (tg_event, tg_tag); END $$");
    for (name, event) in [("s", "ddl_command_start"), ("e", "ddl_command_end"), ("d", "sql_drop"), ("r", "table_rewrite")] {
        execute(&mut s, &format!("CREATE EVENT TRIGGER {name} ON {event} EXECUTE FUNCTION lg()"));
    }
    expect(&mut s, "CREATE TABLE t(a int)", &["ddl_command_start:CREATE TABLE", "ddl_command_end:CREATE TABLE"]);
    expect(
        &mut s,
        "ALTER TABLE t ALTER COLUMN a TYPE bigint",
        &["ddl_command_start:ALTER TABLE", "table_rewrite:ALTER TABLE", "ddl_command_end:ALTER TABLE"],
    );
    execute(&mut s, "ALTER TABLE t ADD COLUMN b int");
    fired(&mut s);
    expect(
        &mut s,
        "ALTER TABLE t DROP COLUMN b",
        &["ddl_command_start:ALTER TABLE", "sql_drop:ALTER TABLE", "ddl_command_end:ALTER TABLE"],
    );
    expect(&mut s, "DROP TABLE IF EXISTS nothere", &["ddl_command_start:DROP TABLE", "ddl_command_end:DROP TABLE"]);
    expect(&mut s, "COMMENT ON EVENT TRIGGER e IS 'hi'", &[]);
    assert_eq!(
        format!("{:?}", rows(&mut s, "SELECT obj_description(oid, 'pg_event_trigger') FROM pg_event_trigger WHERE evtname = 'e'")),
        "[[Text(\"hi\")]]"
    );
    expect(&mut s, "ALTER EVENT TRIGGER s DISABLE", &[]);
    expect(&mut s, "DO $$ BEGIN CREATE VIEW v AS SELECT 1; END $$", &["ddl_command_end:CREATE VIEW"]);
    execute(&mut s, "SET event_triggers = off");
    expect(&mut s, "DROP VIEW v", &[]);
    execute(&mut s, "RESET event_triggers");

    fails(&mut s, "DROP FUNCTION lg()", "cannot drop function lg() because other objects depend on it");
    fails(&mut s, "ALTER EVENT TRIGGER e RENAME TO d", "event trigger \"d\" already exists");
    execute(&mut s, "CREATE ROLE r1");
    fails(&mut s, "ALTER EVENT TRIGGER e OWNER TO r1", "permission denied to change owner of event trigger \"e\"");
    execute(&mut s, "SET ROLE r1");
    fails(&mut s, "DROP EVENT TRIGGER e", "must be owner of event trigger e");
    execute(&mut s, "RESET ROLE");
    fails(&mut s, "DROP EVENT TRIGGER nope", "event trigger \"nope\" does not exist");
    execute(&mut s, "DROP EVENT TRIGGER IF EXISTS nope");
    execute(&mut s, "DROP EVENT TRIGGER s, e");
    execute(&mut s, "DROP FUNCTION lg() CASCADE");
    assert!(rows(&mut s, "SELECT 1 FROM pg_event_trigger").is_empty());
}

#[test]
fn a_failing_start_trigger_stops_the_command() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION no_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'command % is disabled', tg_tag; END $$");
    execute(&mut s, "CREATE EVENT TRIGGER guard ON ddl_command_start WHEN TAG IN ('create table') EXECUTE FUNCTION no_ddl()");
    fails(&mut s, "CREATE TABLE t(a int)", "command CREATE TABLE is disabled");
    execute(&mut s, "CREATE VIEW v AS SELECT 1");
    assert!(rows(&mut s, "SELECT 1 FROM pg_class WHERE relname = 't'").is_empty());
}

#[test]
fn sql_drop_guards_policy_rule_trigger_and_default_removal() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = support::session(&db, "main");
    for sql in [
        "create table t(id int default 1)",
        "create policy p on t",
        "create rule r as on delete to t do nothing",
        "create function f() returns trigger language plpgsql as $$ begin return new; end $$",
        "create trigger tt before insert on t for each row execute function f()",
        "create function guard() returns event_trigger language plpgsql as $$ begin raise exception 'blocked %', tg_tag; end $$",
        "create event trigger g on sql_drop execute function guard()",
    ] {
        support::execute(&mut s, sql);
    }
    for sql in ["drop policy p on t", "drop rule r on t", "drop trigger tt on t", "alter table t alter id drop default"] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.sqlstate.code(), "P0001", "{sql}");
    }
}

#[test]
fn event_drop_listing_uses_actual_temp_namespace() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log(identity text, temp bool);
        CREATE TEMP TABLE temp_test(a int); CREATE TABLE normal_test(a int);
        CREATE FUNCTION report() RETURNS event_trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO log SELECT object_identity,is_temporary FROM pg_event_trigger_dropped_objects(); END $$;
        CREATE EVENT TRIGGER d ON sql_drop EXECUTE FUNCTION report();
        DROP TABLE normal_test,temp_test");
    let temporary = rows(&mut s, "SELECT bool_and(temp) FROM log WHERE identity LIKE '%temp_test%'");
    assert_eq!(temporary, vec![vec![pgarbor_types::Datum::Bool(true)]]);
    let normal = rows(&mut s, "SELECT bool_or(temp) FROM log WHERE identity LIKE '%normal_test%'");
    assert_eq!(normal, vec![vec![pgarbor_types::Datum::Bool(false)]]);
}
