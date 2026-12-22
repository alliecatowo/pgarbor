//! Stored definitions are printed with the names the current search_path needs. Expected text is
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

const SETUP: &[&str] = &[
    "CREATE SCHEMA s",
    "CREATE TYPE s.e AS ENUM ('a', 'b')",
    "CREATE FUNCTION s.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select $1'",
    "CREATE SEQUENCE s.q",
    "CREATE TABLE s.t (a int DEFAULT nextval('s.q'), b s.e DEFAULT 'a'::s.e, \
     c int CHECK (s.f(c) > 0 AND c < 10), d int GENERATED ALWAYS AS (s.f(c) + 1) STORED)",
    "CREATE INDEX ti ON s.t (s.f(a), (a + c)) WHERE s.f(c) > 1 AND a > 0",
    "CREATE VIEW s.v AS SELECT a, s.f(c) AS f, 'a'::s.e AS e FROM s.t WHERE s.f(a) > 0",
    "CREATE POLICY p ON s.t USING (s.f(a) > 1)",
    "CREATE FUNCTION s.g(x s.e DEFAULT 'b'::s.e) RETURNS s.e BEGIN ATOMIC SELECT t.b FROM s.t WHERE t.b = x; END",
    "CREATE FUNCTION s.trg() RETURNS trigger LANGUAGE plpgsql AS 'begin return new; end'",
    "CREATE TRIGGER tr BEFORE UPDATE ON s.t FOR EACH ROW WHEN (s.f(new.a) > 0) EXECUTE FUNCTION s.trg()",
    "CREATE RULE r AS ON INSERT TO s.t WHERE s.f(new.a) > 5 DO ALSO SELECT s.f(1) FROM s.v",
    "CREATE STATISTICS s.st ON (s.f(a)), c FROM s.t",
    "CREATE TABLE s.pt (a int) PARTITION BY RANGE (s.f(a))",
    "CREATE DOMAIN s.d AS int CHECK (s.f(value) > 0) DEFAULT s.f(3)",
];

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in SETUP {
        execute(&mut s, sql);
    }
    (db, s)
}

fn text(s: &mut Session, query: &str) -> String {
    let out = rows(s, query);
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("{query}: {other:?}"),
    }
}

fn check(s: &mut Session, cases: &[(&str, &str)]) {
    for (query, want) in cases {
        assert_eq!(text(s, query), *want, "{query}");
    }
}

#[test]
fn names_on_the_path_lose_their_schema() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = s");
    let view = " SELECT a,\n    f(c) AS f,\n    'a'::e AS e\n   FROM t\n  WHERE (f(a) > 0);";
    check(&mut s, &[
        ("SELECT pg_get_viewdef('v'::regclass)", view),
        ("SELECT definition FROM pg_views WHERE viewname = 'v'", view),
        ("SELECT view_definition FROM information_schema.views WHERE table_name = 'v'", view),
        ("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't'::regclass AND adnum = 1", "nextval('q'::regclass)"),
        ("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't'::regclass AND adnum = 2", "'a'::e"),
        ("SELECT column_default FROM information_schema.columns WHERE table_name = 't' AND column_name = 'b'", "'a'::e"),
        ("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass", "CHECK (((f(c) > 0) AND (c < 10)))"),
        ("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid = 'd'::regtype", "CHECK ((f(VALUE) > 0))"),
        ("SELECT pg_get_indexdef('ti'::regclass)", "CREATE INDEX ti ON s.t USING btree (f(a), ((a + c))) WHERE ((f(c) > 1) AND (a > 0))"),
        ("SELECT qual FROM pg_policies", "(f(a) > 1)"),
        ("SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'tr'",
         "CREATE TRIGGER tr BEFORE UPDATE ON s.t FOR EACH ROW WHEN ((f(new.a) > 0)) EXECUTE FUNCTION trg()"),
        ("SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r'",
         "CREATE RULE r AS\n    ON INSERT TO s.t\n   WHERE (f(new.a) > 5) DO  SELECT f(1) AS f\n   FROM v;"),
        ("SELECT pg_get_function_sqlbody('g'::regproc)", "BEGIN ATOMIC\n SELECT t.b\n    FROM t\n   WHERE (t.b = g.x);\nEND"),
        ("SELECT pg_get_function_arguments('g'::regproc)", "x e DEFAULT 'b'::e"),
        ("SELECT pg_get_statisticsobjdef(oid) FROM pg_statistic_ext", "CREATE STATISTICS s.st ON c, f(a) FROM t"),
        ("SELECT pg_get_partkeydef('pt'::regclass)", "RANGE (f(a))"),
        ("SELECT pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'd'", "f(3)"),
    ]);
}

#[test]
fn names_off_the_path_get_their_schema_back() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = s");
    execute(&mut s, "CREATE VIEW w AS SELECT f(a) AS f FROM t");
    execute(&mut s, "CREATE TABLE t2 (a int DEFAULT f(1), CHECK (f(a) > 1))");
    execute(&mut s, "RESET search_path");
    check(&mut s, &[
        ("SELECT pg_get_viewdef('s.w'::regclass)", " SELECT s.f(a) AS f\n   FROM s.t;"),
        ("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 's.t2'::regclass", "s.f(1)"),
        ("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 's.t2'::regclass", "CHECK ((s.f(a) > 1))"),
    ]);
}

#[test]
fn a_shadowed_builtin_is_qualified() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE FUNCTION s.lower(text) RETURNS text LANGUAGE sql IMMUTABLE AS 'select $1'");
    execute(&mut s, "CREATE TABLE names (n text CHECK (lower(n) <> 'x'), CHECK (s.lower(n) <> 'y'))");
    let both = "SELECT string_agg(pg_get_constraintdef(oid), ' ' ORDER BY oid) FROM pg_constraint \
                WHERE conrelid = 'public.names'::regclass";
    check(&mut s, &[(both, "CHECK ((lower(n) <> 'x'::text)) CHECK ((s.lower(n) <> 'y'::text))")]);
    execute(&mut s, "SET search_path = s, pg_catalog");
    check(&mut s, &[(both, "CHECK ((pg_catalog.lower(n) <> 'x'::text)) CHECK ((lower(n) <> 'y'::text))")]);
}

#[test]
fn pretty_text_drops_parentheses_at_every_level() {
    let (_db, mut s) = setup();
    check(&mut s, &[
        ("SELECT pg_get_constraintdef(oid, true) FROM pg_constraint WHERE conrelid = 's.t'::regclass", "CHECK (s.f(c) > 0 AND c < 10)"),
        ("SELECT pg_get_constraintdef(oid, true) FROM pg_constraint WHERE contypid = 's.d'::regtype", "CHECK (s.f(VALUE) > 0)"),
        ("SELECT pg_get_expr(conbin, 0, true) FROM pg_constraint WHERE contypid = 's.d'::regtype", "s.f(VALUE) > 0"),
        ("SELECT pg_get_indexdef('s.ti'::regclass, 0, true)",
         "CREATE INDEX ti ON s.t USING btree (s.f(a), (a + c)) WHERE s.f(c) > 1 AND a > 0"),
        ("SELECT pg_get_expr(indexprs, indrelid, true) FROM pg_index WHERE indexrelid = 's.ti'::regclass", "s.f(a), a + c"),
        ("SELECT pg_get_expr(adbin, adrelid, true) FROM pg_attrdef WHERE adrelid = 's.t'::regclass AND adnum = 4", "s.f(c) + 1"),
    ]);
}

#[test]
fn printing_takes_no_privilege_on_the_named_schema() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE ROLE reader");
    let view = rows(&mut s, "SELECT 's.v'::regclass::oid::text")[0][0].clone();
    let Datum::Text(view) = view else { panic!("not an OID: {view:?}") };
    execute(&mut s, "SET ROLE reader");
    let shown = text(&mut s, &format!("SELECT pg_get_viewdef({view}::oid)"));
    assert_eq!(shown, " SELECT a,\n    s.f(c) AS f,\n    'a'::s.e AS e\n   FROM s.t\n  WHERE (s.f(a) > 0);");
}

#[test]
fn a_child_check_matches_whatever_path_it_was_written_under() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE s.parent (a int, CONSTRAINT k CHECK (s.f(a) > 0))");
    execute(&mut s, "SET search_path = s");
    execute(&mut s, "CREATE TABLE child (a int, CONSTRAINT k CHECK (f(a) > 0))");
    execute(&mut s, "ALTER TABLE child INHERIT parent");
}

#[test]
fn whole_rows_keep_their_cast() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int, b text)");
    execute(&mut s, "CREATE TYPE pair AS (r t, n int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 'one')");
    for (select, shown, row) in [
        ("(ROW(t.*)::t).id AS x", "(ROW(id, b)::t).id AS x", "1"),
        ("(ROW(t, 7)::pair).r AS x", "(ROW(t.*::t, 7)::pair).r AS x", "(1,one)"),
        ("COALESCE(t.*, ROW(2, 'b')::t) AS x", "COALESCE(t.*, ROW(2, 'b'::text)::t) AS x", "(1,one)"),
        ("ARRAY[t.*, t] AS x", "ARRAY[t.*, t.*] AS x", "{\"(1,one)\",\"(1,one)\"}"),
        ("(t.*)::text", "(t.*)::text AS t", "(1,one)"),
    ] {
        execute(&mut s, &format!("CREATE VIEW v AS SELECT {select} FROM t"));
        assert_eq!(text(&mut s, "SELECT pg_get_viewdef('v'::regclass)"), format!(" SELECT {shown}\n   FROM t;"));
        assert_eq!(text(&mut s, "SELECT v::text FROM (SELECT * FROM v) AS q(v)"), row, "{select}");
        execute(&mut s, "DROP VIEW v");
    }
}

#[test]
fn an_index_takes_its_name_from_the_expression() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b text)");
    execute(&mut s, "CREATE INDEX ON t (lower(b), (a::text), (a + 1))");
    execute(&mut s, "CREATE INDEX ON t (((ROW(a, b)::t).b))");
    let names = "SELECT string_agg(indexname, ' ' ORDER BY indexname) FROM pg_indexes WHERE tablename = 't'";
    assert_eq!(text(&mut s, names), "t_b_idx t_lower_a_expr_idx");
}

#[test]
fn a_materialized_view_is_filled_under_policies_it_does_not_store() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE reader",
        "CREATE TABLE t (a int, twice int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t USING (current_user = 'reader' AND twice > 2)",
        "GRANT SELECT ON t TO reader",
        "GRANT CREATE ON SCHEMA public TO reader",
        "SET ROLE reader",
        "CREATE MATERIALIZED VIEW m AS SELECT a FROM t",
    ] {
        execute(&mut s, sql);
    }
    let kept = "SELECT string_agg(a::text, ',' ORDER BY a) FROM m";
    check(&mut s, &[("SELECT pg_get_viewdef('m'::regclass)", " SELECT a\n   FROM t;"), (kept, "2,3"), ("SELECT string_agg(twice::text, ',' ORDER BY a) FROM t", "4,6")]);
    // The policies of the time it is filled again count.
    for sql in ["RESET ROLE", "DROP POLICY p ON t", "CREATE POLICY p ON t USING (a < 3)", "REFRESH MATERIALIZED VIEW m"] {
        execute(&mut s, sql);
    }
    check(&mut s, &[(kept, "1,2")]);
}

#[test]
fn a_view_names_the_views_it_reads() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, a int)",
        "INSERT INTO t VALUES (1, 2), (2, 3)",
        "CREATE VIEW v AS SELECT id, a FROM t",
        "CREATE VIEW renamed AS SELECT x.p FROM v x(p, q) WHERE x.q > 2",
        "CREATE VIEW locked AS SELECT id FROM v FOR UPDATE",
        "CREATE VIEW whole AS SELECT v FROM v",
        // A definition may even read itself: only reading the view fails.
        "CREATE OR REPLACE VIEW v AS SELECT id, a FROM v",
    ] {
        execute(&mut s, sql);
    }
    check(&mut s, &[
        ("SELECT pg_get_viewdef('locked'::regclass)", " SELECT id\n   FROM v\n FOR UPDATE OF v;"),
        ("SELECT pg_get_viewdef('v'::regclass)", " SELECT id,\n    a\n   FROM v;"),
        ("SELECT format_type(atttypid, NULL) FROM pg_attribute WHERE attrelid = 'whole'::regclass AND attnum = 1", "v"),
    ]);
    execute(&mut s, "CREATE OR REPLACE VIEW v AS SELECT id, a FROM t");
    execute(&mut s, "CREATE FUNCTION g(v) RETURNS int LANGUAGE sql AS 'select $1.a'");
    check(&mut s, &[
        ("SELECT string_agg(p::text, ',') FROM renamed", "2"),
        // A row of a view has the type of the view.
        ("SELECT string_agg(v::text || g(v), ' ' ORDER BY (v).id) FROM whole", "(1,2)2 (2,3)3"),
        ("SELECT string_agg(coalesce(x::text, '-'), ' ' ORDER BY v.id) FROM v LEFT JOIN v x ON x.id = v.id + 1", "(2,3) -"),
    ]);
}
