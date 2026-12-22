//! Materialized view refresh keeps the objects its definition was created with (#93) and runs with
//! `search_path = pg_catalog, pg_temp` (#85).
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn run(session: &mut Session, statements: &[&str]) {
    for sql in statements {
        session.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

fn one(session: &mut Session, sql: &str) -> Vec<String> {
    rows(session, sql).into_iter().map(|r| format!("{r:?}")).collect()
}

/// Same rows as a literal query returns, to compare values without spelling their representation.
fn assert_rows(session: &mut Session, sql: &str, values: &str) {
    let expected = one(session, values);
    assert_eq!(one(session, sql), expected, "{sql}");
}

fn two_schemas(session: &mut Session) {
    run(session, &[
        "CREATE SCHEMA second",
        "CREATE TABLE public.src (a int)",
        "INSERT INTO public.src VALUES (1)",
        "CREATE TABLE second.src (a int)",
        "INSERT INTO second.src VALUES (2)",
    ]);
}

#[test]
fn refresh_keeps_creation_relations_when_search_path_changes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    two_schemas(&mut s);
    run(&mut s, &[
        "CREATE MATERIALIZED VIEW public.mv AS SELECT a FROM src",
        "CREATE VIEW public.v AS SELECT a FROM src",
        "CREATE MATERIALIZED VIEW public.over_view AS SELECT a FROM v",
        "SET search_path = second, public",
        "REFRESH MATERIALIZED VIEW public.mv",
        "REFRESH MATERIALIZED VIEW public.over_view",
    ]);
    assert_rows(&mut s, "SELECT a FROM public.mv", "VALUES (1)");
    assert_rows(&mut s, "SELECT a FROM public.over_view", "VALUES (1)");
    assert_eq!(one(&mut s, "SHOW search_path"), one(&mut s, "SELECT 'second, public'::text"));
}

#[test]
fn refresh_follows_renamed_and_moved_sources() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    two_schemas(&mut s);
    run(&mut s, &[
        "CREATE MATERIALIZED VIEW public.mv AS SELECT a FROM src",
        "SET search_path = second",
        "ALTER TABLE public.src RENAME TO renamed",
        "CREATE TABLE public.src (a int)",
        "INSERT INTO public.renamed VALUES (3)",
        "REFRESH MATERIALIZED VIEW public.mv",
    ]);
    assert_rows(&mut s, "SELECT a FROM public.mv ORDER BY a", "VALUES (1), (3)");
    run(&mut s, &[
        "CREATE SCHEMA third",
        "ALTER TABLE public.renamed SET SCHEMA third",
        "INSERT INTO third.renamed VALUES (4)",
        "REFRESH MATERIALIZED VIEW public.mv",
    ]);
    assert_rows(&mut s, "SELECT a FROM public.mv ORDER BY a", "VALUES (1), (3), (4)");
}

#[test]
fn refresh_keeps_functions_types_and_same_named_sources_apart() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    two_schemas(&mut s);
    run(&mut s, &[
        "CREATE TYPE mood AS ENUM ('ok')",
        "CREATE TYPE second.mood AS ENUM ('other')",
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT $1 + 10'",
        "CREATE FUNCTION second.f(int) RETURNS int LANGUAGE sql AS 'SELECT $1 + 20'",
        "CREATE MATERIALIZED VIEW mv AS SELECT f(x.a) AS x, second.f(y.a) AS y, 'ok'::mood AS m \
         FROM src x, second.src y",
        "SET search_path = second, public",
        "REFRESH MATERIALIZED VIEW public.mv",
    ]);
    assert_rows(&mut s, "SELECT x, y, m::text FROM public.mv", "VALUES (11, 22, 'ok'::text)");
}

#[test]
fn refresh_restricts_search_path_and_restores_it_after_success_and_error() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE SCHEMA app",
        "CREATE TABLE app.flag (fail bool)",
        "INSERT INTO app.flag VALUES (false)",
        "CREATE FUNCTION app.probe() RETURNS text LANGUAGE plpgsql AS $$ BEGIN \
         IF (SELECT fail FROM app.flag) THEN RAISE EXCEPTION 'boom'; END IF; \
         RETURN current_setting('search_path') || ' ' || array_to_string(current_schemas(false), ','); END $$",
        "SET search_path = app, public",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT probe() AS p",
    ]);
    let restricted = "SELECT 'pg_catalog, pg_temp pg_catalog'::text";
    let caller = one(&mut s, "SELECT 'app, public'::text");
    assert_eq!(one(&mut s, "SELECT p FROM app.mv"), one(&mut s, restricted));
    assert_eq!(one(&mut s, "SHOW search_path"), caller);

    run(&mut s, &["UPDATE flag SET fail = true"]);
    assert_eq!(s.simple_query("REFRESH MATERIALIZED VIEW mv").unwrap_err().sqlstate.code(), "P0001");
    assert_eq!(one(&mut s, "SHOW search_path"), caller);
    // The failed refresh kept the old rows, and names resolve with the caller's path again.
    assert_eq!(one(&mut s, "SELECT p FROM mv"), one(&mut s, restricted));

    run(&mut s, &["UPDATE flag SET fail = false", "BEGIN", "REFRESH MATERIALIZED VIEW mv"]);
    assert_eq!(one(&mut s, "SHOW search_path"), caller);
    run(&mut s, &["SET search_path = public", "COMMIT"]);
    assert_eq!(one(&mut s, "SHOW search_path"), one(&mut s, "SELECT 'public'::text"));
}

#[test]
fn function_body_cannot_use_the_caller_path_and_failure_keeps_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE t (a int)",
        "INSERT INTO t VALUES (1)",
        "CREATE FUNCTION g() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 7; END $$",
        "CREATE MATERIALIZED VIEW mv AS SELECT g() AS v",
        "CREATE OR REPLACE FUNCTION g() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT a FROM t); END $$",
    ]);
    assert_eq!(s.simple_query("REFRESH MATERIALIZED VIEW mv").unwrap_err().sqlstate.code(), "42P01");
    assert_rows(&mut s, "SELECT v FROM mv", "VALUES (7)");
}

#[test]
fn refresh_evaluates_domain_checks_and_table_expressions_written_under_the_caller_path() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE FUNCTION positive(int) RETURNS bool IMMUTABLE LANGUAGE sql AS 'SELECT $1 > 0'",
        "CREATE DOMAIN pos AS int CHECK (positive(VALUE))",
        "CREATE TABLE t (a int CHECK (positive(a)))",
        "CREATE INDEX t_idx ON t (positive(a))",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW mv AS SELECT a::pos AS a FROM t",
        "CREATE INDEX mv_partial ON mv (a) WHERE positive(a::int)",
        "REFRESH MATERIALIZED VIEW mv",
    ]);
    assert_rows(&mut s, "SELECT a::int FROM mv", "VALUES (1)");
}

#[test]
fn set_config_and_saved_settings_keep_a_list_value_verbatim() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &["SELECT set_config('search_path', 'app, public', false)"]);
    assert_eq!(one(&mut s, "SHOW search_path"), one(&mut s, "SELECT 'app, public'::text"));
}

#[test]
fn renaming_a_source_keeps_views_bound_from_another_search_path() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    two_schemas(&mut s);
    run(&mut s, &[
        "CREATE TYPE mood AS ENUM ('ok')",
        "CREATE SEQUENCE seq",
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT $1 + 10'",
        "CREATE VIEW v AS WITH c AS (SELECT a FROM src) \
         SELECT f(a) AS x, 'ok'::mood AS m, (SELECT max(a) FROM src) AS y, nextval('seq') AS n FROM c",
        "SET search_path = second",
        "ALTER TABLE public.src RENAME TO renamed",
        "RESET search_path",
    ]);
    assert_rows(&mut s, "SELECT x, m::text, y FROM v", "VALUES (11, 'ok'::text, 1)");
}

#[test]
fn refresh_finds_a_sequence_named_without_a_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", Default::default()).expect("session");
    for sql in [
        "CREATE SCHEMA app",
        "SET search_path = app",
        "CREATE SEQUENCE counter",
        "CREATE MATERIALIZED VIEW mv AS SELECT nextval('counter') AS n",
        "REFRESH MATERIALIZED VIEW mv",
        "SET search_path = public",
        "REFRESH MATERIALIZED VIEW app.mv",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

#[test]
fn concurrent_refresh_tells_apart_values_that_print_alike() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "SET extra_float_digits = 0",
        "CREATE TABLE src (x float8)",
        "INSERT INTO src VALUES ('1.0000000000000002'), ('1.0000000000000004')",
        "CREATE MATERIALIZED VIEW mv AS SELECT x FROM src",
        "CREATE UNIQUE INDEX ON mv (x)",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY mv",
    ]);
    assert_eq!(one(&mut s, "SELECT x FROM mv").len(), 2);
}

#[test]
fn refresh_larger_than_the_spool_memory_keeps_every_row_and_reads_the_old_contents() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE TABLE t (a int)",
        "INSERT INTO t SELECT generate_series(1, 6000)",
    ]);
    run(&mut s, &[
        "CREATE FUNCTION count_old() RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN RETURN 0; END $$",
        "CREATE MATERIALIZED VIEW mv AS SELECT a, repeat('x', 1000) AS pad, (SELECT count_old()) AS old FROM t",
        "CREATE OR REPLACE FUNCTION count_old() RETURNS bigint LANGUAGE plpgsql AS \
         $$ BEGIN RETURN (SELECT count(*) FROM public.mv); END $$",
        "REFRESH MATERIALIZED VIEW mv",
    ]);
    assert_rows(
        &mut s,
        "SELECT count(*), sum(a), sum(length(pad)), min(old), max(old) FROM mv",
        "SELECT 6000::bigint, 18003000::bigint, 6000000::bigint, 6000::bigint, 6000::bigint",
    );
}

#[test]
fn refresh_runs_each_index_predicate_and_expression_once_per_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    run(&mut s, &[
        "CREATE FUNCTION p(a int[]) RETURNS bool IMMUTABLE LANGUAGE plpgsql AS \
         $$ BEGIN RAISE NOTICE 'p %', a[1]; RETURN a[1] > 1; END $$",
        "CREATE TABLE t (a int[])",
        "INSERT INTO t VALUES ('{1,7}'), ('{2,7}'), ('{3,7}')",
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM t",
        "CREATE INDEX g ON mv USING gin (a) WHERE p(a)",
        "CREATE INDEX br ON mv USING brin ((a[1])) WHERE p(a)",
        "CREATE INDEX h ON mv USING hash ((a[1])) WHERE p(a)",
        "CREATE INDEX b ON mv ((a[1])) WHERE p(a)",
    ]);
    let notices = s.simple_query("REFRESH MATERIALIZED VIEW mv").unwrap().remove(0).notices;
    assert_eq!(notices.len(), 4 * 3, "{:?}", notices.iter().map(|n| &n.message).collect::<Vec<_>>());
    assert_rows(
        &mut s,
        "SELECT relname::text, reltuples FROM pg_class WHERE relname IN ('b', 'br', 'g', 'h') ORDER BY 1",
        "VALUES ('b'::text, 2::real), ('br', 1), ('g', 2), ('h', 2)",
    );
}
