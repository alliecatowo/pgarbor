//! `restrict_nonsystem_relation_kind`; values from PostgreSQL 18.7.

use crate::support::{seen, session};
use pgarbor::Database;

#[test]
fn restricted_kinds_of_relations_are_refused() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("create table t(a int); create view v as select a from t; create view w as select a from v")
        .expect("setup");
    let refused = "55000 access to non-system view \"v\" is restricted";
    for (sql, expected) in [
        ("select * from v", ""),
        ("set restrict_nonsystem_relation_kind = 'view'", ""),
        ("select * from v", refused),
        ("select * from w", "55000 access to non-system view \"w\" is restricted"),
        ("insert into v values (1)", refused),
        ("update v set a = 2", refused),
        ("delete from v", refused),
        ("create view x as select * from v", ""),
        ("select count(*) > 0 from pg_catalog.pg_views", "t"),
        ("set restrict_nonsystem_relation_kind = ''", ""),
        ("select * from v", ""),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
