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

#[test]
fn trigger_conditions_and_renamed_expressions_keep_their_functions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA decoy",
        "CREATE FUNCTION public.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 1'",
        "CREATE FUNCTION decoy.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 100'",
        "CREATE TABLE public.w (a int CHECK (f(a) < 50), note text)",
        "CREATE FUNCTION public.mark() RETURNS trigger LANGUAGE plpgsql
           AS 'BEGIN NEW.note := ''fired''; RETURN NEW; END'",
        "CREATE TRIGGER tr BEFORE INSERT ON public.w FOR EACH ROW WHEN (f(NEW.a) = 2) EXECUTE FUNCTION public.mark()",
        "SET search_path = decoy",
        "INSERT INTO public.w (a) VALUES (1), (2)",
        "ALTER TABLE public.w RENAME COLUMN a TO b",
        "INSERT INTO public.w (b) VALUES (1), (3)",
    ]);
    assert_rows(
        &mut s,
        "SELECT b, note FROM public.w ORDER BY b, note",
        "VALUES (1, 'fired'), (1, 'fired'), (2, NULL), (3, NULL)",
    );
}

#[test]
fn sql_standard_bodies_keep_their_objects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA decoy",
        "CREATE FUNCTION public.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 1'",
        "CREATE FUNCTION decoy.f(x int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT x + 100'",
        "CREATE TABLE public.src (a int)",
        "CREATE TABLE decoy.src (a int)",
        "INSERT INTO public.src VALUES (1)",
        "INSERT INTO decoy.src VALUES (2)",
        "CREATE FUNCTION public.total(n int) RETURNS int LANGUAGE sql RETURN (SELECT sum(f(a))::int + n FROM src)",
        "CREATE FUNCTION public.copy() RETURNS void LANGUAGE sql BEGIN ATOMIC
           INSERT INTO decoy.src (a) SELECT a + 10 FROM src;
           UPDATE decoy.src SET a = 0 FROM src s WHERE decoy.src.a = 2;
         END",
        "SET search_path = decoy",
    ]);
    assert_rows(&mut s, "SELECT public.total(5)", "VALUES (7)");
    run(&mut s, &["SELECT public.copy()"]);
    assert_rows(&mut s, "SELECT a FROM public.src", "VALUES (1)");
    assert_rows(&mut s, "SELECT a FROM decoy.src ORDER BY a", "VALUES (0), (11)");
}

#[test]
fn stored_text_keeps_the_operators_of_an_extension_type() {
    for path in ["public", "decoy", "''"] {
        let db = Database::in_memory().unwrap();
        let mut s = session(&db, "main");
        run(&mut s, &[
            "CREATE SCHEMA decoy",
            "CREATE EXTENSION citext",
            "CREATE TABLE public.c (a citext, b citext, CHECK (a IN ('x', 'y')))",
            "CREATE VIEW public.cv AS SELECT a IN ('X') AS i, a IS DISTINCT FROM b AS d, nullif(a, b) IS NULL AS n,
               (a, 1) < (b, 2) AS r, a IN (SELECT b FROM c) AS s FROM c",
        ]);
        assert_rows(
            &mut s,
            "SELECT DISTINCT o.oprname::text FROM pg_depend d JOIN pg_operator o ON o.oid = d.refobjid
             JOIN pg_rewrite w ON w.oid = d.objid AND d.classid = 'pg_rewrite'::regclass
             WHERE d.refclassid = 'pg_operator'::regclass AND w.ev_class = 'cv'::regclass ORDER BY 1",
            "VALUES ('<'), ('=')",
        );
        run(&mut s, &[&format!("SET search_path = {path}"), "INSERT INTO public.c VALUES ('X', 'x')"]);
        assert_rows(&mut s, "SELECT * FROM public.cv", "VALUES (true, false, true, true, true)");
    }
}

#[test]
fn stored_text_keeps_its_text_search_objects() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA decoy",
        "CREATE TEXT SEARCH CONFIGURATION public.cfg (COPY = simple)",
        "CREATE TEXT SEARCH CONFIGURATION decoy.cfg (COPY = english)",
        "CREATE TEXT SEARCH DICTIONARY public.dic (TEMPLATE = simple)",
        "CREATE TABLE public.d (body text, v tsvector GENERATED ALWAYS AS (to_tsvector('cfg', body)) STORED)",
        "CREATE VIEW public.dv AS SELECT ts_lexize('dic', 'Running') AS l",
        "SET search_path = decoy",
        "INSERT INTO public.d VALUES ('running')",
    ]);
    assert_rows(&mut s, "SELECT v::text FROM public.d", "VALUES ('''running'':1')");
    assert_rows(&mut s, "SELECT l::text FROM public.dv", "VALUES ('{running}')");
    for sql in ["DROP TEXT SEARCH CONFIGURATION public.cfg", "DROP TEXT SEARCH DICTIONARY public.dic"] {
        let e = s.simple_query(sql).expect_err(sql);
        assert!(format!("{e:?}").contains("because other objects depend on it"), "{sql}: {e:?}");
    }
}

#[test]
fn text_search_names_in_stored_text_keep_the_object_they_meant() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA mine",
        "CREATE VIEW v AS SELECT to_tsvector('simple', 'the cats')::text AS doc,
           ts_lexize('simple', 'The')::text AS lex",
        "CREATE TEXT SEARCH DICTIONARY mine.simple (TEMPLATE = pg_catalog.simple, STOPWORDS = english)",
        "CREATE TEXT SEARCH CONFIGURATION mine.simple (COPY = pg_catalog.english)",
        "SET search_path = mine, pg_catalog",
    ]);
    // The view recorded the built-in objects, so the user's objects of the same names do not take them.
    assert_rows(&mut s, "SELECT * FROM public.v", "VALUES ('''cats'':2 ''the'':1', '{the}')");

    // A definition stored without those dependencies means what the session's path says, in its order.
    let main = db.engine().branches().get(&pgarbor_branches::BranchRef::Name("main".into())).expect("branch");
    let head = db.engine().branch_head(&main.id, 5).expect("head");
    let snap = pgarbor_catalog::CatalogSnapshot::load(&head.tree).expect("read committed catalog");
    let mine = snap.namespace_by_name("mine").expect("schema").oid;
    let mut path = pgarbor_catalog::ResolvedSearchPath::builtin_default();
    path.effective = vec![mine, pgarbor_catalog::builtin::PG_CATALOG_NAMESPACE];
    let env = pgarbor_catalog::CatalogEnv::with_resolved(snap, path, 10).for_stored_text("'simple'", &[]);
    let name = pgarbor_catalog::ddl::ext_spec::QName { schema: None, name: "simple".into() };
    assert_eq!(env.lookup_ts_config(&name).unwrap().expect("configuration").namespace, mine);
    assert_eq!(env.lookup_ts_dict(&name).unwrap().expect("dictionary").namespace, mine);
}
