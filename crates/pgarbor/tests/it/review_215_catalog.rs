//! Three PostgreSQL 18.7 behaviors: an exclusion constraint keeps its operator's schema when its column is
//! retyped, REFRESH MATERIALIZED VIEW is refused in a read-only transaction before its relation is looked
//! up, and a SQL function's parameter yields to a schema-qualified FROM row.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn retyped_exclusion_keeps_operator_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE SCHEMA ext",
        "CREATE EXTENSION cube SCHEMA ext",
        "CREATE TABLE ex(c ext.cube, EXCLUDE USING gist (c WITH OPERATOR(ext.&&)))",
        "INSERT INTO ex VALUES ('(1,1),(2,2)')",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "ALTER TABLE ex ALTER c TYPE ext.cube"), "");
    assert_eq!(
        seen(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'ex'::regclass AND contype = 'x'"),
        "EXCLUDE USING gist (c WITH OPERATOR(ext.&&))"
    );
    assert_eq!(
        seen(&mut s, "INSERT INTO ex VALUES ('(1,1),(2,2)')"),
        "23P01 conflicting key value violates exclusion constraint \"ex_c_excl\""
    );
}

#[test]
fn refresh_matview_read_only_before_lookup() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN READ ONLY");
    assert_eq!(
        seen(&mut s, "REFRESH MATERIALIZED VIEW nope"),
        "25006 cannot execute REFRESH MATERIALIZED VIEW in a read-only transaction"
    );
    execute(&mut s, "ROLLBACK");
    assert_eq!(seen(&mut s, "REFRESH MATERIALIZED VIEW nope"), "42P01 relation \"nope\" does not exist");
}

#[test]
fn sql_function_parameter_yields_to_schema_qualified_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t(a int)",
        "INSERT INTO s.t VALUES (1), (2)",
        "CREATE FUNCTION s(t s.t) RETURNS SETOF json LANGUAGE sql AS \
         'SELECT row_to_json(s.t.*) FROM s.t'",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT j::text FROM s(row(9)::s.t) AS j"), "{\"a\":1}; {\"a\":2}");
}

#[test]
fn a_not_enforced_key_alone_does_not_stop_truncate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE k(a int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE r(a int REFERENCES k NOT ENFORCED)");
    execute(&mut s, "TRUNCATE k");
    // A table that had triggers keeps being looked at.
    execute(&mut s, "CREATE TABLE p(a int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE c(a int CONSTRAINT fk REFERENCES p)");
    execute(&mut s, "ALTER TABLE c ALTER CONSTRAINT fk NOT ENFORCED");
    assert!(seen(&mut s, "TRUNCATE p").starts_with("0A000"));
    execute(&mut s, "CREATE TABLE q(a int PRIMARY KEY, u int UNIQUE DEFERRABLE)");
    execute(&mut s, "CREATE TABLE qr(a int REFERENCES q NOT ENFORCED)");
    assert!(seen(&mut s, "TRUNCATE q").starts_with("0A000"));
    execute(&mut s, "CREATE TABLE e(a int REFERENCES k)");
    assert!(seen(&mut s, "TRUNCATE k, e").starts_with("0A000"));
}

#[test]
fn the_extra_checks_apply_to_creating_a_routine_only() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let body = "$$ DECLARE a int; BEGIN DECLARE a int; BEGIN RETURN 1; END; END $$";
    execute(&mut s, &format!("CREATE FUNCTION ex() RETURNS int LANGUAGE plpgsql AS {body}"));
    execute(&mut s, "SET plpgsql.extra_errors = 'shadowed_variables'");
    assert_eq!(seen(&mut s, "SELECT ex()"), "1");
    execute(&mut s, "DO $$ DECLARE a int; BEGIN DECLARE a int; BEGIN NULL; END; END $$");
    assert!(seen(&mut s, &format!("CREATE FUNCTION ex2() RETURNS int LANGUAGE plpgsql AS {body}")).starts_with("42712"));
}
