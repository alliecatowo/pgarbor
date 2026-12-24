//! Each INSERT action of a MERGE has its own `OVERRIDING` clause, and the deparsed function keeps it there
//! (PG `transformMergeStmt`, `get_merge_query_def`).

use crate::support::session;
use pgarbor::Database;

#[test]
fn merge_insert_actions_keep_their_own_overriding() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE tgt (id int GENERATED ALWAYS AS IDENTITY, data text); CREATE TABLE src (a int, b text); \
         CREATE FUNCTION mf() RETURNS void LANGUAGE sql BEGIN ATOMIC \
         MERGE INTO tgt t USING src s ON (s.a = t.id) \
         WHEN NOT MATCHED AND (s.a > 0) THEN INSERT (data, id) VALUES (s.b, s.a) \
         WHEN NOT MATCHED THEN INSERT (id, data) OVERRIDING USER VALUE VALUES (s.a, DEFAULT); END",
    )
    .expect("setup");
    let out = format!("{:?}", s.simple_query("SELECT pg_get_functiondef('mf'::regproc)").expect("functiondef"));
    assert!(out.contains("THEN INSERT (data, id)"), "{out}");
    assert!(!out.contains("(data, id) OVERRIDING"), "{out}");
    assert!(out.contains("THEN INSERT (id, data) OVERRIDING USER VALUE"), "{out}");
}
