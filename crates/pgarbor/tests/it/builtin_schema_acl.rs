//! GRANT and REVOKE on the schemas that come with the database. Results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn acl(s: &mut Session, schema: &str) -> Datum {
    rows(s, &format!("SELECT nspacl::text FROM pg_namespace WHERE nspname = '{schema}'")).remove(0).remove(0)
}

fn denied(s: &mut Session, sql: &str, message: &str) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", message), "{sql}");
}

#[test]
fn privileges_on_builtin_schemas_are_stored_and_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("acl.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; CREATE ROLE b; GRANT CREATE ON SCHEMA pg_catalog TO a WITH GRANT OPTION");
    assert_eq!(acl(&mut s, "pg_catalog"), Datum::text("{postgres=UC/postgres,=U/postgres,a=C*/postgres}"));
    execute(&mut s, "SET ROLE a; GRANT CREATE ON SCHEMA pg_catalog TO b; RESET ROLE");
    assert_eq!(acl(&mut s, "pg_catalog"), Datum::text("{postgres=UC/postgres,=U/postgres,a=C*/postgres,b=C/a}"));
    let e = s.simple_query("REVOKE CREATE ON SCHEMA pg_catalog FROM a").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("2BP01", "dependent privileges exist"));
    let e = s.simple_query("DROP ROLE a").unwrap_err();
    assert_eq!(e.sqlstate.code(), "2BP01");
    assert!(e.detail.clone().unwrap_or_default().contains("privileges for schema pg_catalog"));
    // DROP OWNED revokes as the current user, a superuser as the owner: what `a` granted stays, as in PostgreSQL.
    execute(&mut s, "DROP OWNED BY b");
    assert_eq!(acl(&mut s, "pg_catalog"), Datum::text("{postgres=UC/postgres,=U/postgres,a=C*/postgres,b=C/a}"));
    let e = s.simple_query("DROP ROLE b").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.detail.as_deref()), ("2BP01", Some("privileges for schema pg_catalog")));
    execute(&mut s, "SET ROLE a; REVOKE CREATE ON SCHEMA pg_catalog FROM b; RESET ROLE; DROP ROLE b");
    execute(&mut s, "REVOKE USAGE ON SCHEMA pg_catalog, information_schema FROM PUBLIC");
    drop(s);
    db.close().unwrap();
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    assert_eq!(acl(&mut s, "information_schema"), Datum::text("{postgres=UC/postgres}"));
    execute(&mut s, "SET ROLE a");
    assert_eq!(
        rows(&mut s, "SELECT has_schema_privilege('pg_catalog', 'usage'), has_schema_privilege('pg_catalog', 'create')"),
        vec![vec![Datum::Bool(false), Datum::Bool(true)]]
    );
    // An unqualified name still finds pg_catalog; naming the schema takes USAGE on it.
    assert_eq!(rows(&mut s, "SELECT count(*) > 0 FROM pg_class"), vec![vec![Datum::Bool(true)]]);
    denied(&mut s, "SELECT * FROM pg_catalog.pg_class", "permission denied for schema pg_catalog");
    denied(&mut s, "SELECT * FROM information_schema.tables", "permission denied for schema information_schema");
    execute(&mut s, "RESET ROLE; DROP OWNED BY a; DROP ROLE a");
    // As PostgreSQL leaves it: written out, though it is the default.
    assert_eq!(acl(&mut s, "pg_catalog"), Datum::text("{postgres=UC/postgres}"));
    execute(&mut s, "GRANT USAGE ON SCHEMA pg_catalog TO PUBLIC");
    assert_eq!(acl(&mut s, "pg_catalog"), Datum::text("{postgres=UC/postgres,=U/postgres}"));
}

#[test]
fn schema_wide_grants_reach_builtin_functions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; GRANT ALL ON ALL SEQUENCES IN SCHEMA pg_catalog TO a");
    execute(&mut s, "REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA information_schema FROM PUBLIC; SET ROLE a");
    denied(
        &mut s,
        "SELECT information_schema._pg_truetypid(a, t) FROM pg_attribute a, pg_type t LIMIT 1",
        "permission denied for function _pg_truetypid",
    );
}
