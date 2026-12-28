//! USAGE on a schema decides which names a role can resolve (expectations taken from PG 18.6).
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

/// Schema `s` holds one object of each kind, all granted to PUBLIC; role `d` has no USAGE on it.
fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE d",
        "CREATE SCHEMA s",
        "CREATE SCHEMA o",
        "GRANT USAGE ON SCHEMA o TO d",
        "GRANT CREATE ON SCHEMA public TO PUBLIC",
        "CREATE TABLE s.t(a int)",
        "INSERT INTO s.t VALUES (1), (2)",
        "CREATE SEQUENCE s.sq",
        "CREATE TYPE s.en AS ENUM ('x', 'y')",
        "CREATE FUNCTION s.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 + 1'",
        "CREATE PROCEDURE s.p() LANGUAGE sql AS 'SELECT 1'",
        "CREATE OPERATOR s.### (FUNCTION = int4pl, LEFTARG = int, RIGHTARG = int)",
        "CREATE COLLATION s.co FROM \"C\"",
        "CREATE TEXT SEARCH CONFIGURATION s.tc (COPY = pg_catalog.simple)",
        "GRANT ALL ON s.t, s.sq TO PUBLIC",
    ] {
        execute(&mut s, sql);
    }
    (db, s)
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn denied(s: &mut Session, sql: &str) {
    assert_eq!(error(s, sql), ("42501".into(), "permission denied for schema s".into()), "{sql}");
}

fn text(s: &mut Session, sql: &str) -> String {
    match &rows(s, sql)[0][0] {
        Datum::Text(t) => t.clone(),
        other => panic!("expected text for {sql}: {other:?}"),
    }
}

#[test]
fn unqualified_names_skip_a_schema_without_usage() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = s");
    execute(&mut s, "SET ROLE d");
    for (sql, code, message) in [
        ("SELECT * FROM t", "42P01", "relation \"t\" does not exist"),
        ("INSERT INTO t VALUES (3)", "42P01", "relation \"t\" does not exist"),
        ("UPDATE t SET a = 3", "42P01", "relation \"t\" does not exist"),
        ("DELETE FROM t", "42P01", "relation \"t\" does not exist"),
        ("TRUNCATE t", "42P01", "relation \"t\" does not exist"),
        ("COPY t TO STDOUT", "42P01", "relation \"t\" does not exist"),
        ("DROP TABLE t", "42P01", "table \"t\" does not exist"),
        ("SELECT nextval('sq')", "42P01", "relation \"sq\" does not exist"),
        ("SELECT 'x'::en", "42704", "type \"en\" does not exist"),
        ("SELECT f(1)", "42883", "function f(integer) does not exist"),
        ("CALL p()", "42883", "procedure p() does not exist"),
        ("SELECT 1 ### 2", "42883", "operator does not exist: integer ### integer"),
        ("SELECT 'a' COLLATE co", "42704", "collation \"co\" for encoding \"UTF8\" does not exist"),
        ("SELECT to_tsvector('tc', 'a')", "42704", "text search configuration \"tc\" does not exist"),
        ("CREATE TABLE n(a int)", "3F000", "no schema has been selected to create in"),
    ] {
        assert_eq!(error(&mut s, sql), (code.into(), message.into()), "{sql}");
    }
    let hidden = "SELECT to_regclass('t') IS NULL AND to_regtype('en') IS NULL AND to_regproc('f') IS NULL \
                  AND current_schema() IS NULL AND current_schemas(true) = '{pg_catalog}'";
    assert_eq!(rows(&mut s, hidden), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_later_schema_answers_for_a_forbidden_one() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE o.t(a int)");
    execute(&mut s, "INSERT INTO o.t VALUES (9)");
    execute(&mut s, "GRANT SELECT ON o.t TO d");
    execute(&mut s, "SET search_path = s, o, public");
    execute(&mut s, "CREATE VIEW public.names AS SELECT oid::regclass::text AS n FROM pg_class WHERE relname = 't'");
    assert_eq!(rows(&mut s, "SELECT a FROM t ORDER BY a"), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    execute(&mut s, "SET ROLE d");
    assert_eq!(rows(&mut s, "SELECT * FROM t"), vec![vec![Datum::Int4(9)]]);
    let names = "SELECT string_agg(oid::regclass::text, ' ' ORDER BY oid) FROM pg_class WHERE relname = 't'";
    assert_eq!(text(&mut s, names), "s.t t");
    // The first usable schema is where new objects go, if the role may create there.
    assert_eq!(error(&mut s, "CREATE TABLE n(a int)"), ("42501".into(), "permission denied for schema o".into()));
    execute(&mut s, "SET search_path = s, public");
    execute(&mut s, "CREATE TABLE n(a int)");
    assert_eq!(text(&mut s, "SELECT relnamespace::regnamespace::text FROM pg_class WHERE relname = 'n'"), "public");
}

#[test]
fn qualified_names_need_usage() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET ROLE d");
    for sql in [
        "SELECT * FROM s.t",
        "SELECT * FROM s.missing",
        "INSERT INTO s.t VALUES (3)",
        "DROP TABLE IF EXISTS s.missing",
        "DROP COLLATION IF EXISTS s.co",
        "SELECT nextval('s.sq')",
        "SELECT to_regclass('s.t')",
        "SELECT has_table_privilege('s.t', 'select')",
        "SELECT 'x'::s.en",
        "SELECT s.f(1)",
        "CALL s.p()",
        "SELECT 1 OPERATOR(s.###) 2",
        "SELECT 'a' COLLATE s.co",
        "SELECT to_tsvector('s.tc', 'a')",
        "CREATE TABLE n(a int REFERENCES s.t)",
        "CREATE TABLE n(LIKE s.t)",
        "CREATE VIEW n AS SELECT * FROM s.t",
        "GRANT SELECT ON ALL TABLES IN SCHEMA s TO PUBLIC",
        "COMMENT ON TABLE s.t IS 'x'",
        "CREATE FUNCTION n() RETURNS int LANGUAGE plpgsql AS 'DECLARE v s.t.a%TYPE; BEGIN RETURN 1; END'",
        "DO 'BEGIN PERFORM * FROM s.t; END'",
        "DO 'DECLARE v s.t%ROWTYPE; BEGIN END'",
    ] {
        denied(&mut s, sql);
    }
}

#[test]
fn stored_definitions_keep_the_objects_they_name() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = s, public");
    for sql in [
        "CREATE TABLE public.w(a int DEFAULT f(1), b int GENERATED ALWAYS AS (f(a)) STORED, e en DEFAULT 'x', \
         n bigint DEFAULT nextval('sq'), c text COLLATE co, CHECK (f(a) > 0), CHECK (e <> 'y'))",
        "CREATE INDEX ON public.w (f(a))",
        "CREATE VIEW public.v AS SELECT a, f(a) AS fa, 'x'::en AS e, (SELECT count(*) FROM t) AS n FROM t",
        "CREATE FUNCTION public.atomic(x en, n int) RETURNS bigint LANGUAGE sql \
         BEGIN ATOMIC INSERT INTO t SELECT n WHERE x = 'y'; SELECT sum(f(a)) + 0 * nextval('sq') FROM t WHERE x = 'x'; END",
        "CREATE FUNCTION public.nested() RETURNS bigint RETURN atomic('x', 1) + (SELECT max(fa) FROM v)",
        "CREATE TABLE public.r(a int)",
        "ALTER TABLE public.r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON public.r USING (f(a) > 3) WITH CHECK (EXISTS (SELECT 1 FROM t))",
        "CREATE TABLE public.q(a int)",
        "CREATE RULE q AS ON INSERT TO public.q DO ALSO INSERT INTO t VALUES (f(new.a))",
        "GRANT ALL ON ALL TABLES IN SCHEMA public TO PUBLIC",
        "SET ROLE d",
    ] {
        execute(&mut s, sql);
    }
    let one = "INSERT INTO w(c) VALUES ('z') RETURNING a, b, n";
    assert_eq!(rows(&mut s, one), vec![vec![Datum::Int4(2), Datum::Int4(3), Datum::Int8(1)]]);
    assert!(error(&mut s, "INSERT INTO w(a) VALUES (-5)").1.contains("violates check constraint"));
    let view = "SELECT a, fa, n FROM v WHERE a = 1";
    assert_eq!(rows(&mut s, view), vec![vec![Datum::Int4(1), Datum::Int4(2), Datum::Int8(2)]]);
    denied(&mut s, "SELECT atomic('x'::s.en, 1)");
    assert_eq!(rows(&mut s, "SELECT atomic('x', 1), nested()"), vec![vec![Datum::Int8(5), Datum::Int8(8)]]);
    execute(&mut s, "INSERT INTO r VALUES (1), (5)");
    assert_eq!(rows(&mut s, "SELECT * FROM r"), vec![vec![Datum::Int4(5)]]);
    execute(&mut s, "INSERT INTO q VALUES (6)");
    assert_eq!(rows(&mut s, "SELECT max(a) FROM v"), vec![vec![Datum::Int4(7)]]);
    // Names written in the statement itself are still the caller's.
    assert_eq!(error(&mut s, "SELECT * FROM w WHERE f(a) = 1").0, "42883");
}

#[test]
fn analysed_statements_follow_the_role() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = s, public");
    execute(&mut s, "CREATE FUNCTION public.pl() RETURNS bigint LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT count(*) FROM t); END'");
    execute(
        &mut s,
        "CREATE FUNCTION public.definer() RETURNS bigint LANGUAGE plpgsql SECURITY DEFINER AS 'BEGIN RETURN (SELECT count(*) FROM t); END'",
    );
    execute(&mut s, "PREPARE q AS SELECT count(*) FROM t");
    let two = vec![vec![Datum::Int8(2)]];
    let missing = ("42P01".to_string(), "relation \"t\" does not exist".to_string());
    for _ in 0..2 {
        for sql in ["EXECUTE q", "SELECT pl()", "SELECT definer()"] {
            assert_eq!(rows(&mut s, sql), two, "{sql}");
        }
        execute(&mut s, "SET ROLE d");
        assert_eq!(rows(&mut s, "SELECT definer()"), two);
        assert_eq!(error(&mut s, "EXECUTE q"), missing);
        assert_eq!(error(&mut s, "SELECT pl()"), missing);
        execute(&mut s, "RESET ROLE");
    }
    // A prepared statement also follows the setting itself.
    execute(&mut s, "CREATE TABLE o.t(a int)");
    execute(&mut s, "SET search_path = o");
    assert_eq!(rows(&mut s, "EXECUTE q"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn usage_comes_from_grants_memberships_and_predefined_roles() {
    let (_db, mut s) = setup();
    for sql in ["CREATE ROLE g", "GRANT USAGE ON SCHEMA s TO g", "SET search_path = s"] {
        execute(&mut s, sql);
    }
    let two = vec![vec![Datum::Int8(2)]];
    let read = "SELECT count(*) FROM t";
    for (grant, revoke, usable) in [
        ("GRANT g TO d", "REVOKE g FROM d", true),
        ("GRANT g TO d WITH INHERIT FALSE", "REVOKE g FROM d", false),
        ("GRANT pg_read_all_data TO d", "REVOKE pg_read_all_data FROM d", true),
        ("GRANT pg_write_all_data TO d", "REVOKE pg_write_all_data FROM d", true),
        ("GRANT USAGE ON SCHEMA s TO d", "REVOKE USAGE ON SCHEMA s FROM d", true),
        ("GRANT CREATE ON SCHEMA s TO d", "REVOKE CREATE ON SCHEMA s FROM d", false),
        ("ALTER ROLE d SUPERUSER", "ALTER ROLE d NOSUPERUSER", true),
    ] {
        execute(&mut s, grant);
        execute(&mut s, "SET ROLE d");
        if usable {
            assert_eq!(rows(&mut s, read), two, "{grant}");
            assert_eq!(rows(&mut s, "SELECT count(*) FROM s.t"), two, "{grant}");
        } else {
            assert_eq!(error(&mut s, read).0, "42P01", "{grant}");
            denied(&mut s, "SELECT count(*) FROM s.t");
        }
        let has = rows(&mut s, "SELECT has_schema_privilege('s', 'usage')");
        assert_eq!(has, vec![vec![Datum::Bool(usable)]], "{grant}");
        execute(&mut s, "RESET ROLE");
        execute(&mut s, revoke);
    }
    // The path follows a grant and a new schema inside one statement.
    execute(&mut s, "ALTER SCHEMA s OWNER TO d");
    execute(&mut s, "SET ROLE d");
    let block = "DO $$ BEGIN REVOKE ALL ON SCHEMA s FROM d; PERFORM * FROM t; END $$";
    assert_eq!(error(&mut s, block), ("42P01".into(), "relation \"t\" does not exist".into()));
    assert_eq!(rows(&mut s, read), two);
}

#[test]
fn the_path_reaches_a_schema_made_inside_the_statement() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = public");
    assert_eq!(text(&mut s, "SELECT current_schema()::text"), "public");
    execute(&mut s, "SET search_path = later, public");
    execute(&mut s, "DO $$ BEGIN CREATE SCHEMA later; CREATE TABLE made(a int); END $$");
    assert_eq!(text(&mut s, "SELECT relnamespace::regnamespace::text FROM pg_class WHERE relname = 'made'"), "later");
    assert_eq!(text(&mut s, "SELECT current_schema()::text"), "later");
}

#[test]
fn creating_without_usage_works_only_for_a_plain_table() {
    let (_db, mut s) = setup();
    execute(&mut s, "GRANT CREATE ON SCHEMA s TO d");
    execute(&mut s, "CREATE TABLE public.src(a int DEFAULT 1)");
    execute(&mut s, "GRANT ALL ON public.src TO d");
    execute(&mut s, "SET ROLE d");
    for sql in [
        "CREATE TABLE s.n1(a int NOT NULL DEFAULT 1 CHECK (a > 0))",
        "CREATE TABLE s.n2(LIKE public.src)",
        "CREATE TABLE s.n3 AS SELECT 1 AS a",
        "CREATE VIEW s.n4 AS SELECT 1 AS a",
        "CREATE OPERATOR s.#### (FUNCTION = int4pl, LEFTARG = int, RIGHTARG = int)",
    ] {
        execute(&mut s, sql);
    }
    for sql in [
        "CREATE TABLE s.k(a int PRIMARY KEY)",
        "CREATE TABLE s.k(a serial)",
        "CREATE TABLE s.k(a int GENERATED ALWAYS AS IDENTITY)",
        "CREATE TABLE s.k(LIKE public.src INCLUDING DEFAULTS)",
        "CREATE INDEX ON s.n1 (a)",
        "ALTER TABLE s.n1 ADD b int",
        "DROP TABLE s.n1",
    ] {
        denied(&mut s, sql);
    }
    // An existing operator is found although its schema may not be used.
    let again = "CREATE OPERATOR s.#### (FUNCTION = int4pl, LEFTARG = int, RIGHTARG = int)";
    assert_eq!(error(&mut s, again), ("42723".into(), "operator #### already exists".into()));
}

#[test]
fn select_from_a_view_needs_select_on_the_view_itself() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE b(a int, b int)",
        "INSERT INTO b VALUES (1, 2)",
        "CREATE VIEW v AS SELECT a, b FROM b",
        "CREATE VIEW o AS SELECT a, b FROM v",
        "GRANT ALL ON v TO r",
        "REVOKE ALL ON v FROM r",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    let denied_v = ("42501".to_string(), "permission denied for view v".to_string());
    assert_eq!(error(&mut s, "SELECT a FROM v"), denied_v);
    execute(&mut s, "RESET ROLE; GRANT SELECT (a) ON v TO r; SET ROLE r");
    assert_eq!(rows(&mut s, "SELECT a FROM v"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM v"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(error(&mut s, "SELECT b FROM v"), denied_v);
    // A view read through another one is checked as the outer view's owner.
    execute(&mut s, "RESET ROLE; GRANT SELECT ON o TO r; SET ROLE r");
    assert_eq!(rows(&mut s, "SELECT a, b FROM o"), vec![vec![Datum::Int4(1), Datum::Int4(2)]]);
}

// A scan the planner proves empty still needs its privileges.

fn column_grant_setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "GRANT USAGE ON SCHEMA public TO r",
        "CREATE TABLE t (secret int, pub int)",
        "CREATE TABLE u (a int)",
        "CREATE TABLE p (secret int) PARTITION BY RANGE (secret)",
        "GRANT SELECT (pub) ON t TO r",
        "GRANT SELECT ON u TO r",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    (db, s)
}

#[test]
fn a_false_condition_keeps_the_privilege_checks() {
    let (_db, mut s) = column_grant_setup();
    for (sql, table) in [
        ("SELECT secret FROM t WHERE false", "t"),
        ("SELECT secret FROM t WHERE secret = 1 AND false", "t"),
        ("SELECT pub FROM t WHERE false AND secret = 1", "t"),
        ("SELECT * FROM u JOIN t ON true WHERE 1 = 0", "t"),
        ("SELECT t FROM t WHERE false", "t"),
        ("SELECT count(*) FROM (SELECT secret FROM t) s WHERE false", "t"),
        ("SELECT (SELECT secret FROM t) FROM u WHERE false", "t"),
        ("SELECT secret FROM p", "p"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.clone()), ("42501", format!("permission denied for table {table}")), "{sql}");
    }
}

#[test]
fn a_false_condition_needs_no_more_than_the_scan() {
    let (_db, mut s) = column_grant_setup();
    for sql in [
        "SELECT pub FROM t WHERE false",
        "SELECT 1 FROM u, t WHERE false",
        "SELECT 1 FROM u WHERE false AND EXISTS (SELECT secret FROM t)",
    ] {
        assert!(rows(&mut s, sql).is_empty(), "{sql}");
    }
}
