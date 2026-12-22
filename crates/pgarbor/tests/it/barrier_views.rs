//! A condition that could tell of a row it is given is not evaluated for rows that a `security_barrier` view hides.
//! The expected results are PostgreSQL 18.6's.
use crate::support::session;
use pgarbor::Database;

#[test]
fn a_leaky_condition_sees_only_the_rows_of_the_view() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE t(id int, owner text, secret text); \
         INSERT INTO t VALUES (1, 'me', 'mine'), (2, 'other', 'hidden'); \
         CREATE FUNCTION leak(text) RETURNS boolean LANGUAGE plpgsql IMMUTABLE COST 0.0000001 \
             AS $$ BEGIN RAISE NOTICE '%', $1; RETURN true; END $$; \
         CREATE VIEW v WITH (security_barrier) AS SELECT id, secret FROM t WHERE owner = 'me'; \
         CREATE VIEW locking WITH (security_barrier) AS SELECT id, secret FROM t WHERE owner = 'me' FOR UPDATE",
    )
    .expect("setup");
    let mut told = Vec::new();
    for sql in [
        "SELECT * FROM v WHERE leak(secret)",
        "SELECT * FROM v WHERE leak(secret) FOR UPDATE",
        "SELECT * FROM (SELECT id, secret FROM v FOR UPDATE) q WHERE leak(secret)",
        "SELECT * FROM (SELECT id, secret FROM v FOR UPDATE OFFSET 0) q WHERE leak(secret)",
        "SELECT * FROM locking WHERE leak(secret)",
        "SELECT * FROM locking WHERE leak(secret) FOR UPDATE",
    ] {
        let out = s.simple_query(sql).expect(sql);
        let notices: Vec<_> = out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect();
        if notices != ["mine"] {
            told.push((sql, notices));
        }
    }
    assert_eq!(told, []);
}
