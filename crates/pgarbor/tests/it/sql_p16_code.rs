//! PostgreSQL 18.6 behavior around set-returning functions, PL/pgSQL and triggers.
use crate::support;
use pgarbor::{Database, StatementResult};
use support::{execute, rows, session};

#[test]
fn conditional_expressions_refuse_set_returning_arguments() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION srf(int) RETURNS SETOF int LANGUAGE sql AS 'select generate_series(1,$1)'");
    for (sql, code, message) in [
        ("SELECT coalesce(srf(2), 0)", "0A000", "set-returning functions are not allowed in COALESCE"),
        ("SELECT CASE WHEN true THEN srf(2) END", "0A000", "set-returning functions are not allowed in CASE"),
        ("SELECT CASE WHEN srf(2) > 0 THEN 1 END", "42804", "argument of CASE/WHEN must not return a set"),
        ("SELECT true AND srf(2) > 0", "42804", "argument of AND must not return a set"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message), "{sql}");
    }
    execute(&mut s, "SELECT coalesce((SELECT srf(1)), 0)");
}

#[test]
fn deferred_trigger_notices_travel_with_the_committing_statement() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (k int)");
    execute(
        &mut s,
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ begin raise notice 'fired'; return null; end $$",
    );
    execute(
        &mut s,
        "CREATE CONSTRAINT TRIGGER c AFTER INSERT ON p DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION tf()",
    );
    let out = s.simple_query("INSERT INTO p VALUES (1)").unwrap();
    let notices: Vec<_> = out.iter().flat_map(|st| &st.notices).map(|n| n.message.as_str()).collect();
    assert_eq!(notices, ["fired"]);
}

#[test]
fn a_cte_statement_trigger_follows_the_outer_rows_it_fed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE q (a int)");
    execute(&mut s, "INSERT INTO q VALUES (1), (2)");
    execute(
        &mut s,
        "CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS \
         $$ begin raise notice '% % %', tg_level, tg_op, coalesce(new.a, old.a); return null; end $$",
    );
    execute(&mut s, "CREATE TRIGGER r AFTER INSERT OR DELETE ON q FOR EACH ROW EXECUTE FUNCTION tr()");
    execute(&mut s, "CREATE TRIGGER s AFTER DELETE ON q FOR EACH STATEMENT EXECUTE FUNCTION tr()");
    let out = s.simple_query("WITH d AS (DELETE FROM q RETURNING *) INSERT INTO q SELECT * FROM d").unwrap();
    let notices: Vec<_> = out.iter().flat_map(|st| &st.notices).map(|n| n.message.as_str()).collect();
    assert_eq!(notices, ["ROW DELETE 1", "ROW INSERT 1", "ROW DELETE 2", "ROW INSERT 2", "STATEMENT DELETE <NULL>"]);
}

#[test]
fn dropped_objects_of_a_view_are_listed_as_postgresql_orders_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int PRIMARY KEY)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t");
    execute(
        &mut s,
        "CREATE FUNCTION ed() RETURNS event_trigger LANGUAGE plpgsql AS $$ declare r record; begin \
         for r in select * from pg_event_trigger_dropped_objects() loop \
         raise notice '% % %', r.object_type, r.object_name, r.object_identity; end loop; end $$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER e ON sql_drop EXECUTE FUNCTION ed()");
    for (sql, listed) in [
        (
            "DROP VIEW v",
            vec![
                "view v public.v",
                "type v public.v",
                "type _v public.v[]",
                "rule <NULL> \"_RETURN\" on public.v",
            ],
        ),
        (
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
            vec!["table constraint <NULL> t_pkey on public.t", "index t_pkey public.t_pkey"],
        ),
    ] {
        let out = s.simple_query(sql).unwrap();
        let notices: Vec<_> = out.iter().flat_map(|st| &st.notices).map(|n| n.message.as_str()).collect();
        assert_eq!(notices, listed, "{sql}");
    }
}

#[test]
fn rules_leave_the_tag_and_on_conflict_of_the_statement_as_postgresql_does() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (k int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE lg (k int)");
    execute(&mut s, "CREATE RULE r AS ON DELETE TO t DO INSTEAD INSERT INTO lg VALUES (old.k) RETURNING k");
    execute(&mut s, "CREATE VIEW vw AS SELECT * FROM t");
    execute(&mut s, "CREATE RULE r2 AS ON INSERT TO vw DO ALSO INSERT INTO lg VALUES (new.k)");
    execute(&mut s, "INSERT INTO vw VALUES (7) ON CONFLICT (k) DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![pgarbor_types::Datum::Int8(1)]]);
    let out = s.simple_query("DELETE FROM t RETURNING *").unwrap();
    let tags: Vec<_> = out
        .iter()
        .filter_map(|st| match &st.result {
            StatementResult::Rows { tag, .. } => Some(tag.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tags, ["DELETE 0"]);
}

#[test]
fn plpgsql_compile_errors_carry_postgresql_codes_and_texts() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, code, message) in [
        ("DO $$ begin continue; end $$", "42601", "CONTINUE cannot be used outside a loop"),
        (
            "DO $$ declare x int not null; begin end $$",
            "22004",
            "variable \"x\" must have a default value, since it's declared NOT NULL",
        ),
        ("DO $$ begin for i in reverse loop end loop; end $$", "42601", "missing expression at or near \"loop\""),
        ("DO $$ begin return next 1; end $$", "42804", "cannot use RETURN NEXT in a non-SETOF function"),
        ("DO $$ declare c refcursor; begin open c; end $$", "42601", "syntax error, expected \"FOR\" at or near \";\""),
        (
            "CREATE FUNCTION g() RETURNS SETOF int LANGUAGE plpgsql AS $$ begin return 1; end $$",
            "42804",
            "RETURN cannot have a parameter in function returning set",
        ),
        (
            "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ begin return 1; end $$",
            "42601",
            "RETURN cannot have a parameter in a procedure",
        ),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message), "{sql}");
    }
}

#[test]
fn plpgsql_context_lines_name_only_what_postgresql_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, context) in [
        (
            "DO $$ declare r record; begin r.x := 1; end $$",
            "PL/pgSQL assignment \"r.x := 1\"\nPL/pgSQL function inline_code_block line 1 at assignment",
        ),
        ("DO $$ begin execute 'commit'; end $$", "PL/pgSQL function inline_code_block line 1 at EXECUTE"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.context.as_deref(), Some(context), "{sql}");
    }
}

#[test]
fn every_out_parameter_needs_an_input_that_determines_its_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "CREATE FUNCTION a(anycompatiblearray, text) RETURNS TABLE(x anyelement, y anyarray) \
               LANGUAGE plpgsql AS $$ begin return next; end $$";
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P13", "cannot determine result data type"));
}

#[test]
fn a_rule_returning_constant_keeps_its_column_name_in_pg_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (k int)");
    execute(&mut s, "CREATE TABLE lg (k int)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO t DO INSTEAD INSERT INTO lg VALUES (old.k) RETURNING 0");
    let found = rows(&mut s, "SELECT definition LIKE '%RETURNING 0 AS \"?column?\";' FROM pg_rules WHERE rulename = 'u'");
    assert_eq!(found, vec![vec![pgarbor_types::Datum::Bool(true)]]);
}
