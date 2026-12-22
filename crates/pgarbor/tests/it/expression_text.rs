//! `pg_get_expr` and `pg_policies`: the layout of stored expressions, and which names they qualify. Results are
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn new_session(dir: &tempfile::TempDir) -> (Database, Session) {
    let db = Database::create(&dir.path().join("text.pga"), OpenOptions::default()).unwrap();
    let s = session(&db, "main");
    (db, s)
}

fn texts(s: &mut Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().flatten().collect()
}

#[test]
fn policy_conditions_are_laid_out_and_qualified() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE SCHEMA s; SET search_path = s; CREATE TABLE t(id int); CREATE TABLE u(tid int, w text); \
         CREATE POLICY a ON t USING (id IN (SELECT tid FROM u)); \
         CREATE POLICY b ON t USING (EXISTS (SELECT 1 FROM u WHERE u.tid = t.id AND w = 'x')) \
             WITH CHECK (id > (SELECT max(tid) FROM u)); \
         CREATE POLICY c ON t USING (CASE WHEN id > 3 THEN true ELSE id = 1 END)",
    );
    let qual = "SELECT qual FROM pg_policies ORDER BY policyname";
    let case = "\nCASE\n    WHEN (id > 3) THEN true\n    ELSE (id = 1)\nEND";
    assert_eq!(
        texts(&mut s, qual),
        [
            Datum::text("(id IN ( SELECT u.tid\n   FROM u))"),
            Datum::text("(EXISTS ( SELECT 1\n   FROM u\n  WHERE ((u.tid = t.id) AND (u.w = 'x'::text))))"),
            Datum::text(case),
        ]
    );
    execute(&mut s, "SET search_path = public");
    let want = [
        Datum::text("(id IN ( SELECT u.tid\n   FROM s.u))"),
        Datum::text("(EXISTS ( SELECT 1\n   FROM s.u\n  WHERE ((u.tid = t.id) AND (u.w = 'x'::text))))"),
        Datum::text(case),
    ];
    assert_eq!(texts(&mut s, qual), want);
    assert_eq!(texts(&mut s, "SELECT pg_get_expr(polqual, polrelid) FROM pg_policy ORDER BY polname"), want);
    let check = "SELECT with_check FROM pg_policies WHERE policyname = 'b'";
    assert_eq!(texts(&mut s, check), [Datum::text("(id > ( SELECT max(u.tid) AS max\n   FROM s.u))")]);
}

#[test]
fn get_expr_prints_for_the_search_path_and_pretty() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE SCHEMA s; SET search_path = s; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'; \
         CREATE TABLE d(a int DEFAULT f(), b int GENERATED ALWAYS AS (a + 1) STORED, \
                        CHECK (a > 0 AND b > 0 OR a IS NULL)); SET search_path = public",
    );
    let defaults = "SELECT pg_get_expr(adbin, adrelid, PRETTY) FROM pg_attrdef ORDER BY adnum";
    let text = |s: &mut Session, pretty: &str| texts(s, &defaults.replace("PRETTY", pretty));
    assert_eq!(text(&mut s, "false"), [Datum::text("s.f()"), Datum::text("(a + 1)")]);
    assert_eq!(text(&mut s, "true"), [Datum::text("s.f()"), Datum::text("a + 1")]);
    let check = "SELECT pg_get_expr(conbin, conrelid, true) FROM pg_constraint WHERE conrelid = 's.d'::regclass";
    assert_eq!(texts(&mut s, check), [Datum::text("a > 0 AND b > 0 OR a IS NULL")]);
    assert_eq!(texts(&mut s, "SELECT pg_get_expr('x', 0)"), [Datum::text("x")]);
    assert_eq!(texts(&mut s, "SELECT pg_get_expr('x', 999999)"), [Datum::Null]);
}

#[test]
fn distinct_from_a_plain_null_is_a_null_test() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE TYPE c AS (a int, b text); CREATE TABLE t(r c, j json, x int); \
         INSERT INTO t VALUES (row(null, null), '{}', NULL)",
    );
    // json has no `=` operator, and a row of nulls is not a null.
    let row = "SELECT r IS DISTINCT FROM NULL, r IS NULL, j IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM x FROM t";
    assert_eq!(texts(&mut s, row), vec![Datum::Bool(true); 4]);
    execute(
        &mut s,
        "CREATE VIEW v AS SELECT r IS DISTINCT FROM NULL a, r IS NOT DISTINCT FROM NULL b, NULL IS DISTINCT FROM x c FROM t",
    );
    let want = " SELECT (r IS DISTINCT FROM NULL) AS a,\n    (r IS NOT DISTINCT FROM NULL) AS b,\n    \
                (x IS NOT NULL) AS c\n   FROM t;";
    assert_eq!(texts(&mut s, "SELECT pg_get_viewdef('v')"), [Datum::text(want)]);
}

#[test]
fn a_stored_literal_with_a_collation_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE TABLE t(x text CHECK (x > 'a' COLLATE \"C\")); INSERT INTO t VALUES ('b'), ('c'); \
         GRANT SELECT ON t TO r; ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p ON t USING (x = 'c' COLLATE \"C\")",
    );
    assert_eq!(texts(&mut s, "SELECT qual FROM pg_policies"), [Datum::text("(x = ('c'::text COLLATE \"C\"))")]);
    execute(&mut s, "SET ROLE r");
    assert_eq!(texts(&mut s, "SELECT x FROM t"), [Datum::text("c")]);
}
