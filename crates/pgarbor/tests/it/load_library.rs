//! `LOAD`, reserved setting prefixes and the temporary namespace made by asking for the current schema.
//! Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn is_error(s: &mut Session, sql: &str, state: &str, message: &str) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
}

#[test]
fn load_reserves_the_prefix_of_plpgsql() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET plpgsql.extra_foo_warnings = true");
    execute(&mut s, "LOAD 'plpgsql'");
    let gone = "unrecognized configuration parameter \"plpgsql.extra_foo_warnings\"";
    is_error(&mut s, "SHOW plpgsql.extra_foo_warnings", "42704", gone);
    let reserved = "invalid configuration parameter name \"plpgsql.extra_foo_warnings\"";
    is_error(&mut s, "SET plpgsql.extra_foo_warnings = true", "42602", reserved);
    is_error(&mut s, "LOAD 'nosuch'", "58P01", "could not access file \"nosuch\": No such file or directory");
    execute(&mut s, "CREATE ROLE loader");
    execute(&mut s, "SET ROLE loader");
    is_error(&mut s, "LOAD 'plpgsql'", "42501", "access to library \"plpgsql\" is not allowed");
}

#[test]
fn running_plpgsql_reserves_its_prefix() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "DO $$BEGIN END$$");
    let reserved = "invalid configuration parameter name \"plpgsql.nosuch\"";
    is_error(&mut s, "SELECT set_config('plpgsql.nosuch', '1', false)", "42602", reserved);
}

#[test]
fn asking_for_the_current_schema_makes_the_temporary_one() {
    let db = Database::in_memory().expect("create");
    for sql in ["SELECT current_schema ~ '^pg_temp_'", "SELECT current_schemas(false)::text ~ 'pg_temp_'"] {
        let mut s = session(&db, "main");
        execute(&mut s, "SET search_path = pg_temp");
        execute(&mut s, "BEGIN");
        assert_eq!(rows(&mut s, sql), [[Datum::Bool(true)]], "{sql}");
        let refused = "cannot PREPARE a transaction that has operated on temporary objects";
        is_error(&mut s, "PREPARE TRANSACTION 'x'", "0A000", refused);
    }
}

#[test]
fn settings_have_their_flags() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT pg_settings_get_flags('Work_Mem')::text, pg_settings_get_flags('default_statistics_target')::text, \
        pg_settings_get_flags('does_not_exist') IS NULL";
    let text = |t: &str| Datum::Text(t.to_string());
    assert_eq!(rows(&mut s, sql), [[text("{EXPLAIN}"), text("{}"), Datum::Bool(true)]]);
}
