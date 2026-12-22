//! `pg_init_privs`, which pg_dump reads. Expected values were observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn initial_privileges_of_builtin_objects() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let counts = "SELECT classoid::regclass::text || ' ' || (objsubid > 0)::text || ' ' || count(*)::text \
                  FROM pg_init_privs GROUP BY classoid, objsubid > 0 ORDER BY 1";
    let want: Vec<Vec<Datum>> = ["pg_class false 144", "pg_class true 17", "pg_namespace false 2", "pg_proc false 66"]
        .iter()
        .map(|t| vec![Datum::Text((*t).into())])
        .collect();
    assert_eq!(rows(&mut s, counts), want);
    // Later grants leave the initial privileges alone.
    execute(&mut s, "REVOKE SELECT ON pg_class FROM public");
    assert_eq!(
        rows(&mut s, "SELECT initprivs::text FROM pg_init_privs WHERE objoid = 'pg_class'::regclass AND objsubid = 0"),
        vec![vec![Datum::Text("{postgres=arwdDxtm/postgres,=r/postgres}".into())]]
    );
}

#[test]
fn acl_arrays_compare_for_equality_but_have_no_order() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let joined = "SELECT count(*)::text FROM pg_class c JOIN pg_init_privs i ON i.objoid = c.oid AND i.objsubid = 0 \
                  AND i.classoid = 'pg_class'::regclass WHERE c.relacl IS DISTINCT FROM i.initprivs";
    assert_eq!(rows(&mut s, joined), vec![vec![Datum::Text("0".into())]]);
    let err = s.simple_query("SELECT '{=r/postgres}'::aclitem[] < '{}'").expect_err("unordered");
    assert_eq!(err.message, "could not identify a comparison function for type aclitem");
}

#[test]
fn acl_arrays_group_by_hashing() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT count(*)::text FROM (VALUES ('=r/postgres'::aclitem), ('=r/postgres')) v(a) GROUP BY a";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Text("2".into())]]);
}
