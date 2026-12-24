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
    // A file that is there is not reported as missing: PostgreSQL fails in the loader, PGArbor has none.
    let dir = tempfile::tempdir().expect("dir");
    let library = dir.path().join("lib.so");
    std::fs::write(&library, "not a library").expect("write");
    for path in [library.clone(), library.with_extension("")] {
        let e = s.simple_query(&format!("LOAD '{}'", path.display())).expect_err("load");
        assert_eq!(e.sqlstate.code(), "0A000");
    }
    let gone = dir.path().join("gone");
    let message = format!("could not access file \"{}\": No such file or directory", gone.display());
    is_error(&mut s, &format!("LOAD '{}'", gone.display()), "58P01", &message);
    execute(&mut s, "CREATE ROLE loader");
    execute(&mut s, "SET ROLE loader");
    is_error(&mut s, "LOAD 'plpgsql'", "42501", "access to library \"plpgsql\" is not allowed");
}

/// The settings PL/pgSQL defines keep their values when it is loaded, and are set as before.
#[test]
fn loading_plpgsql_keeps_the_settings_it_defines() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET plpgsql.print_strict_params = on");
    execute(&mut s, "LOAD 'plpgsql'");
    execute(&mut s, "SET plpgsql.extra_errors = 'too_many_rows'");
    let found = rows(&mut s, "SELECT current_setting('plpgsql.print_strict_params'), current_setting('plpgsql.extra_errors')");
    assert_eq!(found, [[Datum::Text("on".into()), Datum::Text("too_many_rows".into())]]);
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

#[test]
fn another_sessions_temporary_table_is_not_read_or_changed() {
    let db = Database::in_memory().expect("create");
    let mut owner = session(&db, "main");
    execute(&mut owner, "CREATE TEMP TABLE ot (a int PRIMARY KEY)");
    let mut s = session(&db, "main");
    let found = rows(&mut s, "SELECT relnamespace::regnamespace::text FROM pg_class WHERE relname = 'ot'");
    let Datum::Text(schema) = &found[0][0] else { panic!("no schema") };
    let t = format!("{schema}.ot");
    for (sql, what) in [
        (format!("SELECT * FROM {t}"), "access"),
        (format!("INSERT INTO {t} VALUES (1)"), "access"),
        (format!("DELETE FROM {t}"), "access"),
        (format!("TRUNCATE {t}"), "truncate"),
        (format!("ALTER TABLE {t} ADD b int"), "alter"),
    ] {
        is_error(&mut s, &sql, "0A000", &format!("cannot {what} temporary tables of other sessions"));
    }
    let message = "cannot create indexes on temporary tables of other sessions";
    is_error(&mut s, &format!("CREATE INDEX ON {t} (a)"), "0A000", message);
}

/// PostgreSQL refuses another session's temporary relation where its pages are read, so COPY, REINDEX,
/// CLUSTER and the sequence functions fail while a plain EXPLAIN shows a plan.
#[test]
fn another_sessions_temporary_relations_are_refused_where_they_are_read() {
    let db = Database::in_memory().expect("create");
    let mut owner = session(&db, "main");
    execute(&mut owner, "CREATE TEMP TABLE ot (a int PRIMARY KEY)");
    execute(&mut owner, "CREATE TEMP SEQUENCE os");
    let mut s = session(&db, "main");
    let found = rows(&mut s, "SELECT relnamespace::regnamespace::text FROM pg_class WHERE relname = 'ot'");
    let Datum::Text(schema) = &found[0][0] else { panic!("no schema") };
    let (t, q) = (format!("{schema}.ot"), format!("{schema}.os"));
    for (sql, what) in [
        (format!("COPY {t} TO STDOUT"), "access"),
        (format!("SELECT nextval('{q}')"), "access"),
        (format!("SELECT setval('{q}', 50)"), "access"),
        (format!("ALTER SEQUENCE {q} RESTART 9"), "access"),
        (format!("SELECT last_value FROM {q}"), "access"),
        (format!("SELECT count(*) FROM {q}"), "access"),
        (format!("REINDEX TABLE {t}"), "reindex"),
        (format!("REINDEX INDEX {t}_pkey"), "reindex"),
        (format!("CLUSTER {t} USING ot_pkey"), "cluster"),
        (format!("EXPLAIN ANALYZE SELECT * FROM {t}"), "access"),
    ] {
        is_error(&mut s, &sql, "0A000", &format!("cannot {what} temporary tables of other sessions"));
    }
    assert!(!rows(&mut s, &format!("EXPLAIN SELECT * FROM {t}")).is_empty());
    assert_eq!(rows(&mut owner, "SELECT nextval('os')"), [[Datum::Int8(1)]]);
}
