//! Stored expressions and views keep the objects they were written with, whatever the reader's
//! search_path is (PostgreSQL stores OIDs).
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn run(session: &mut Session, statements: &[&str]) {
    for sql in statements {
        session.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

fn assert_rows(session: &mut Session, sql: &str, values: &str) {
    let expected = format!("{:?}", rows(session, values));
    assert_eq!(format!("{:?}", rows(session, sql)), expected, "{sql}");
}

/// Objects in `public`, same-named decoys in `decoy`, then `search_path` at the decoys.
fn setup(session: &mut Session, path: &str) {
    run(session, &[
        "CREATE SCHEMA decoy",
        "CREATE TYPE public.mood AS ENUM ('ok', 'bad')",
        "CREATE TYPE decoy.mood AS ENUM ('other')",
        "CREATE FUNCTION public.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 1'",
        "CREATE FUNCTION decoy.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 100'",
        "CREATE TABLE public.src (a int)",
        "INSERT INTO public.src VALUES (1)",
        "CREATE TABLE decoy.src (a int)",
        "INSERT INTO decoy.src VALUES (2)",
        "CREATE DOMAIN public.small AS int CHECK (public.f(VALUE) < 10)",
        "CREATE TABLE public.t (id serial, m mood DEFAULT 'ok'::mood, a int DEFAULT f(1),
           g int GENERATED ALWAYS AS (f(a)) STORED, s small, CHECK (f(a) > 0 AND m <> 'bad'::mood))",
        "CREATE UNIQUE INDEX t_f ON public.t (f(id))",
        "CREATE VIEW public.v AS SELECT a, f(a) AS b FROM src",
        "CREATE FUNCTION public.d(x int DEFAULT f(1)) RETURNS int LANGUAGE sql AS 'SELECT x'",
    ]);
    run(session, &[&format!("SET search_path = {path}")]);
}

#[test]
fn stored_text_ignores_the_readers_search_path() {
    for path in ["decoy", "pg_catalog"] {
        let db = Database::in_memory().unwrap();
        let mut s = session(&db, "main");
        setup(&mut s, path);
        run(&mut s, &[
            "INSERT INTO public.t (s) VALUES (3)",
            "INSERT INTO public.t (a) VALUES (5) ON CONFLICT DO NOTHING",
            "UPDATE public.t SET a = a WHERE id = 1",
        ]);
        assert_rows(&mut s, "SELECT id, m::text, a, g FROM public.t ORDER BY id", "VALUES (1, 'ok', 2, 3), (2, 'ok', 5, 6)");
        assert_rows(&mut s, "SELECT * FROM public.v", "VALUES (1, 2)");
        assert_rows(&mut s, "SELECT public.d()", "VALUES (2)");
        assert!(s.simple_query("INSERT INTO public.t (s) VALUES (20)").is_err(), "domain CHECK uses public.f");
    }
}

#[test]
fn policy_sub_selects_record_and_keep_their_relations() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA decoy",
        "CREATE TABLE public.allowed (v int)",
        "INSERT INTO public.allowed VALUES (1)",
        "CREATE TABLE decoy.allowed (v int)",
        "INSERT INTO decoy.allowed VALUES (2)",
        "CREATE TABLE public.t (a int)",
        "INSERT INTO public.t VALUES (1), (2)",
        "CREATE POLICY p ON public.t USING (EXISTS (SELECT 1 FROM allowed x WHERE x.v = a))",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY",
        "CREATE ROLE reader",
        "GRANT USAGE ON SCHEMA public, decoy TO reader",
        "GRANT SELECT ON decoy.allowed TO reader",
        "GRANT SELECT ON public.t, public.allowed TO reader",
        "SET ROLE reader",
        "SET search_path = decoy",
    ]);
    assert_rows(&mut s, "SELECT a FROM public.t ORDER BY a", "VALUES (1)");

    let main = db.engine().branches().get(&pgarbor_branches::BranchRef::Name("main".into())).expect("branch");
    let head = db.engine().branch_head(&main.id, 5).expect("head");
    let snap = pgarbor_catalog::CatalogSnapshot::load(&head.tree).expect("read committed catalog");
    let public = snap.namespace_by_name("public").expect("public schema");
    let allowed = snap.class_in_namespace(public.oid, "allowed").expect("public.allowed");
    let t = snap.class_in_namespace(public.oid, "t").expect("public.t");
    let stored = snap.relation(t.oid()).expect("table").policies[0].using.as_ref().expect("USING expression");
    assert!(stored.depends_on.iter().any(|dep| dep.class == pgarbor_catalog::model::ObjClass::Relation
        && dep.oid == allowed.oid()), "policy dependencies: {:?}", stored.depends_on);
}

#[test]
fn updatable_views_and_security_definer_functions_keep_their_objects() {
    for path in ["decoy", "''"] {
        let db = Database::in_memory().unwrap();
        let mut s = session(&db, "main");
        setup(&mut s, "public");
        run(&mut s, &[
            "CREATE VIEW public.w AS SELECT a FROM src WHERE f(a) = 2",
            "CREATE FUNCTION public.add() RETURNS void LANGUAGE sql SECURITY DEFINER SET search_path = ''
               AS 'INSERT INTO public.t (s) VALUES (3)'",
            &format!("SET search_path = {path}"),
            "UPDATE public.w SET a = 1",
            "SELECT public.add()",
        ]);
        assert_rows(&mut s, "SELECT * FROM public.w", "VALUES (1)");
        assert_rows(&mut s, "SELECT id, a, g FROM public.t", "VALUES (1, 2, 3)");
    }
}

#[test]
fn on_conflict_update_follows_a_partitions_own_column_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE p (x int, k int PRIMARY KEY, a int, b int, g int GENERATED ALWAYS AS (a + 1) STORED)
           PARTITION BY LIST (k)",
        "ALTER TABLE p DROP COLUMN x",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
        "INSERT INTO p (k, a, b) VALUES (1, 10, 100)",
        "INSERT INTO p (k, a, b) VALUES (1, 20, 200) ON CONFLICT (k) DO UPDATE SET a = p.a + excluded.a WHERE p.b = 100",
    ]);
    assert_rows(&mut s, "SELECT k, a, b, g FROM p", "VALUES (1, 30, 100, 31)");
}
