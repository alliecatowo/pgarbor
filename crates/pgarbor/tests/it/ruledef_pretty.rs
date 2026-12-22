//! `pg_get_ruledef(oid, true)` drops redundant parentheses (PostgreSQL 18.6).
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn pretty_rule_definition() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "create table r (a int, b int); create table l (a int, b int); \
         create rule r2 as on delete to r where (old.a > 0 and old.b > 1) or old.a = 5 \
         do instead delete from l where (a = old.a and b = 1) or a = 2",
    )
    .expect("setup");
    let sql = "select pg_get_ruledef(oid, true) from pg_rewrite where rulename = 'r2'";
    let out = s.simple_query(sql).expect("ruledef");
    let want = "CREATE RULE r2 AS\n    ON DELETE TO r\n   WHERE old.a > 0 AND old.b > 1 OR old.a = 5 DO INSTEAD  DELETE FROM l\n  \
                WHERE l.a = old.a AND l.b = 1 OR l.a = 2;";
    match &out.last().expect("statement").result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows[0][0], Datum::Text(want.into())),
        other => panic!("expected rows: {other:?}"),
    }
}
