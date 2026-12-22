//! Tables with row security seen from the statement and from their policies. Results are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn text(s: &mut Session, query: &str) -> String {
    let rows = rows(s, query);
    let words = rows.iter().map(|row| match row.as_slice() {
        [Datum::Text(word)] => word.as_str(),
        other => panic!("expected one text column from {query}: {other:?}"),
    });
    words.collect::<Vec<_>>().join(" ")
}

/// `c.t` with the given policy, in a session of a role that it applies to.
fn secured(db: &Database, policy: &str) -> Session {
    let mut s = session(db, "main");
    execute(
        &mut s,
        "CREATE SCHEMA c; CREATE ROLE r; GRANT ALL ON SCHEMA c TO r;
         CREATE TABLE c.t (id int PRIMARY KEY, o text, n int GENERATED ALWAYS AS (id * 2) VIRTUAL);
         INSERT INTO c.t VALUES (1, 'a'), (2, 'b'), (3, 'c'); CREATE VIEW c.v AS SELECT id, o FROM c.t;
         CREATE TABLE c.six (n int); INSERT INTO c.six VALUES (6);
         GRANT ALL ON c.t, c.v, c.six TO r; ALTER TABLE c.t ENABLE ROW LEVEL SECURITY",
    );
    execute(&mut s, &format!("CREATE POLICY p ON c.t {policy}; SET ROLE r"));
    s
}

#[test]
fn a_policy_computes_virtual_columns() {
    // Read as NULL, the column would show every row here.
    let db = Database::in_memory().expect("database");
    let mut s = secured(&db, "USING (n IS NULL)");
    assert_eq!(text(&mut s, "SELECT id::text FROM c.t"), "");
    execute(&mut s, "UPDATE c.t SET o = 'x'; DELETE FROM c.t; RESET ROLE");
    assert_eq!(text(&mut s, "SELECT o FROM c.t ORDER BY id"), "a b c");
    for policy in [
        "USING (n = 6)",
        "USING (EXISTS (SELECT FROM c.six WHERE six.n = t.n))",
        "USING (t::text LIKE '%,6)')",
    ] {
        let db = Database::in_memory().expect("database");
        let mut s = secured(&db, policy);
        assert_eq!(text(&mut s, "SELECT t::text FROM c.t"), "(3,c,6)", "{policy}");
        assert_eq!(text(&mut s, "UPDATE c.t SET o = 'x' RETURNING n::text"), "6", "{policy}");
        let error = s.simple_query("INSERT INTO c.t VALUES (4, 'd')").expect_err("new row");
        assert_eq!(error.message, "new row violates row-level security policy for table \"t\"", "{policy}");
        execute(&mut s, "DELETE FROM c.t; INSERT INTO c.t VALUES (3, 'again')");
    }
}

#[test]
fn a_secured_table_and_a_view_go_by_their_schema() {
    let db = Database::in_memory().expect("database");
    let mut s = secured(&db, "USING (id > 1)");
    for (query, expected) in [
        ("SELECT c.t.id::text FROM c.t WHERE c.t.id < 9 ORDER BY c.t.id", "2 3"),
        ("SELECT c.t.n::text FROM c.t ORDER BY 1", "4 6"),
        ("SELECT o || n FROM c.t GROUP BY c.t.id ORDER BY 1", "b4 c6"),
        ("SELECT (c.t.*)::text FROM c.t ORDER BY 1", "(2,b,4) (3,c,6)"),
        ("SELECT (SELECT c.t.o) FROM c.t ORDER BY 1", "b c"),
        ("SELECT pg_typeof(t)::text FROM c.t LIMIT 1", "c.t"),
        ("SELECT c.v.o FROM c.v ORDER BY c.v.id", "a b c"),
        ("SELECT pg_typeof(v)::text FROM c.v LIMIT 1", "c.v"),
    ] {
        assert_eq!(text(&mut s, query), expected, "{query}");
    }
    for (query, message, hint) in [
        ("SELECT c.v.id FROM c.v w", "invalid reference to FROM-clause entry for table \"v\"", Some("Perhaps you meant to reference the table alias \"w\".")),
        ("SELECT public.t.id FROM c.t", "invalid reference to FROM-clause entry for table \"t\"", None),
        ("SELECT t.id FROM c.t a", "missing FROM-clause entry for table \"t\"", None),
    ] {
        let error = s.simple_query(query).expect_err(query);
        assert_eq!((error.message.as_str(), error.hint.as_deref()), (message, hint), "{query}");
    }
}
