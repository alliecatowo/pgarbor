//! `currtid2` answers by the kind of relation, with PostgreSQL 18.6's messages.

use crate::support::session;
use pgarbor::Database;

#[test]
fn currtid2_follows_the_kind_of_the_relation() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE t (a int); CREATE INDEX i ON t (a); CREATE TABLE p (a int) PARTITION BY RANGE (a); \
         CREATE VIEW v AS SELECT ctid, a FROM t; CREATE VIEW n AS SELECT a FROM t",
    )
    .expect("schema");
    let mut probe = |name: &str| {
        let sql = format!("SELECT currtid2('{name}', '(0,1)')::text");
        match s.simple_query(&sql) {
            Ok(out) => format!("{:?}", out.len()),
            Err(e) => e.message,
        }
    };
    assert_eq!(probe("t"), "tid (0, 1) is not valid for relation \"t\"");
    assert_eq!(probe("v"), "tid (0, 1) is not valid for relation \"t\"");
    assert_eq!(probe("i"), "cannot open relation \"i\"");
    assert_eq!(probe("p"), "cannot look at latest visible tid for relation \"public.p\"");
    assert_eq!(probe("n"), "currtid cannot handle views with no CTID");
}
