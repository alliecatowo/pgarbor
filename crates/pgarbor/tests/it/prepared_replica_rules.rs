//! A prepared INSERT follows `session_replication_role` when it runs: the rule enabled `R` fires only
//! under `replica`, the rule enabled `O` only otherwise. Values are PostgreSQL 18.6's (oracle).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn execute_follows_the_replication_role_it_runs_under() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s
        .simple_query(
            "CREATE TABLE t(a int); CREATE TABLE lg(x int); \
             CREATE RULE r_o AS ON INSERT TO t DO ALSO INSERT INTO lg VALUES (10); \
             CREATE RULE r_r AS ON INSERT TO t DO ALSO INSERT INTO lg VALUES (100); \
             ALTER TABLE t ENABLE REPLICA RULE r_r; \
             PREPARE p(int) AS INSERT INTO t VALUES ($1); \
             SET session_replication_role = replica; EXECUTE p(1); \
             RESET session_replication_role; EXECUTE p(2); \
             SELECT string_agg(x::text, ',' ORDER BY x) FROM lg",
        )
        .expect("script");
    match &out.last().expect("a result").result {
        StatementResult::Rows { rows, .. } => {
            assert_eq!(rows, &vec![vec![Datum::Text("10,100".into())]]);
        }
        other => panic!("expected rows: {other:?}"),
    }
}
