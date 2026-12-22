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
