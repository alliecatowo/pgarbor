//! PostgreSQL 18.6 behavior around set-returning functions, PL/pgSQL and triggers.
mod support;
use pgarbor::Database;
use support::{execute, session};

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
