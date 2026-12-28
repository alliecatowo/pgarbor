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
fn object_identities_name_the_sessions_temporary_schema_pg_temp() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE t(a int)");
    execute(&mut s, "CREATE FUNCTION pg_temp.f(pg_temp.t) RETURNS int LANGUAGE sql AS 'select 1'");
    let table = "'pg_class'::regclass, 't'::regclass, 0";
    let function = "'pg_proc'::regclass, (SELECT oid FROM pg_proc WHERE proname = 'f'), 0";
    let schema = "'pg_namespace'::regclass, pg_my_temp_schema(), 0";
    // Only the schema and name columns, and a function's identity, keep the physical name.
    for (object, expected) in [
        (table, "schema LIKE 'pg\\_temp\\_%' AND identity = 'pg_temp.t'"),
        (function, "schema LIKE 'pg\\_temp\\_%' AND identity = schema || '.f(pg_temp.t)'"),
        (schema, "name LIKE 'pg\\_temp\\_%' AND identity = 'pg_temp'"),
    ] {
        let got = rows(&mut s, &format!("SELECT {expected} FROM pg_identify_object({object})"));
        assert_eq!(format!("{got:?}"), "[[Bool(true)]]", "{object}");
    }
    for (object, names) in [(table, "{pg_temp,t}"), (function, "{pg_temp,f}"), (schema, "{pg_temp}")] {
        let got = rows(&mut s, &format!("SELECT object_names::text FROM pg_identify_object_as_address({object})"));
        assert_eq!(format!("{got:?}"), format!("[[Text({names:?})]]"), "{object}");
    }
}

#[test]
fn dropped_parts_of_a_temporary_table_are_listed_in_pg_temp() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS 'begin return new; end'");
    execute(
        &mut s,
        "CREATE TEMP TABLE t(a int DEFAULT 1);
         CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION g(); CREATE POLICY p ON t;
         CREATE FUNCTION l() RETURNS event_trigger LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN
           FOR r IN SELECT * FROM pg_event_trigger_dropped_objects() LOOP
             RAISE NOTICE '% % % %', r.object_type, r.schema_name, r.object_identity, r.is_temporary;
           END LOOP; END $$;
         CREATE EVENT TRIGGER e ON sql_drop EXECUTE FUNCTION l()",
    );
    for (sql, listed) in [
        ("DROP TRIGGER tg ON t", "trigger pg_temp tg on pg_temp.t t"),
        ("DROP POLICY p ON t", "policy pg_temp p on pg_temp.t t"),
        ("ALTER TABLE t ALTER a DROP DEFAULT", "default value pg_temp for pg_temp.t.a t"),
    ] {
        let notices: Vec<_> = s.simple_query(sql).expect(sql).into_iter().flat_map(|o| o.notices).map(|n| n.message.clone()).collect();
        assert_eq!(notices, [listed], "{sql}");
    }
}

#[test]
fn ddl_command_start_fires_before_reindex_checks_its_tablespace() {
    // PG runs the ddl_command_start triggers in ProcessUtility, before ExecReindex looks up the tablespace:
    // a trigger that raises wins over the 42704 of a missing tablespace.
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE FUNCTION boom() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$");
    execute(&mut s, "CREATE EVENT TRIGGER boom_start ON ddl_command_start EXECUTE FUNCTION boom()");
    fails(&mut s, "REINDEX (TABLESPACE nope) TABLE t", "boom");
    execute(&mut s, "DROP EVENT TRIGGER boom_start");
    fails(&mut s, "REINDEX (TABLESPACE nope) TABLE t", "tablespace \"nope\" does not exist");
}

#[test]
fn a_table_rewrite_for_two_reasons_fires_once_with_both() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler;
         CREATE TABLE log(reason int);
         CREATE FUNCTION rw() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (pg_event_trigger_table_rewrite_reason()); END $$;
         CREATE EVENT TRIGGER t ON table_rewrite EXECUTE FUNCTION rw();
         CREATE TABLE r(a int);
         ALTER TABLE r SET ACCESS METHOD heap2, ALTER COLUMN a TYPE bigint;",
    )
    .expect("setup");
    let seen = format!("{:?}", s.simple_query("SELECT string_agg(reason::text, ',') FROM log").expect("log"));
    assert!(seen.contains("\"12\""), "{seen}");
}
