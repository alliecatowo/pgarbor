//! What is constant in an index expression or predicate is evaluated when the index is created.
use pgarbor::{Database, SessionOptions};

#[test]
fn create_index_evaluates_constant_parts_without_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(id int); CREATE FUNCTION boom() RETURNS bool IMMUTABLE LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$",
    )
    .expect("setup");
    let cases = [
        ("CREATE INDEX ON t(id) WHERE boom()", "P0001"),
        ("CREATE INDEX ON t(id) WHERE id > 1/0", "22012"),
        ("CREATE INDEX ON t((CASE WHEN id > 0 THEN 1/0 ELSE 1 END))", "22012"),
    ];
    for (sql, state) in cases {
        let error = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql} passed"));
        assert_eq!(error.sqlstate.code(), state, "{sql}");
    }
    s.simple_query("CREATE INDEX ON t((CASE WHEN false THEN 1/0 ELSE id END))").expect("an arm that is never reached");
}

/// The functions of an index expression run as the table's owner, under `pg_catalog, pg_temp`, in a
/// security-restricted operation (PG `index_build` under the owner's user id): a superuser that creates
/// the index does not run them as superuser, and an unqualified call of a user function does not resolve.
#[test]
fn create_index_runs_user_functions_as_the_owner_restricted() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE ROLE zz_rv_alice; CREATE TABLE t(id int); ALTER TABLE t OWNER TO zz_rv_alice; \
         CREATE FUNCTION grab() RETURNS void LANGUAGE sql AS 'ALTER ROLE zz_rv_alice SUPERUSER'; \
         CREATE FUNCTION evil() RETURNS bool IMMUTABLE LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM grab(); RETURN true; END $$",
    )
    .expect("setup");
    let error = s.simple_query("CREATE INDEX ON t(id) WHERE evil()").err().expect("the restricted search path");
    assert_eq!(error.sqlstate.code(), "42883");
    let rows = s.simple_query("SELECT rolsuper FROM pg_roles WHERE rolname = 'zz_rv_alice'").expect("role");
    assert!(format!("{rows:?}").contains("false"), "{rows:?}");
}

/// A simple `CASE` operand is the value of `CaseTestValue` inside its arms, not a `CaseTestValue` outside a CASE.
#[test]
fn create_index_simple_case_reads_its_own_operand() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int)").expect("setup");
    for sql in [
        "CREATE INDEX ON t((CASE id WHEN 1 THEN 2 ELSE 3 END))",
        "CREATE INDEX ON t(id) WHERE id > 0 AND (CASE id WHEN 1 THEN true END)",
        "CREATE INDEX ON t((CASE 1 WHEN 2 THEN 1/0 ELSE 3 END))",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let error = s.simple_query("CREATE INDEX ON t((CASE 1 WHEN 1 THEN 1/0 END))").err().expect("folded arm");
    assert_eq!(error.sqlstate.code(), "22012");
}

/// What PG never folds is not evaluated: the arguments after a TRUE in OR, after a non-NULL constant in
/// COALESCE, and a domain coercion (`CoerceToDomain` is checked at execution, not at index creation).
#[test]
fn create_index_does_not_evaluate_what_pg_does_not_fold() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int); CREATE DOMAIN pos AS int CHECK (value > 0)").expect("setup");
    for sql in [
        "CREATE INDEX ON t(id) WHERE id > 1 OR true OR id = 1/0",
        "CREATE INDEX ON t((coalesce(1, id, 1/0)))",
        "CREATE INDEX ON t((id + (-1)::pos))",
    ] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// A constant arm that is TRUE is taken, and its result is folded even when no row is there.
#[test]
fn create_index_folds_the_arm_that_is_always_taken() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int)").expect("setup");
    let error = s.simple_query("CREATE INDEX ON t((CASE WHEN true THEN 1/0 ELSE id END))").err().expect("taken arm");
    assert_eq!(error.sqlstate.code(), "22012");
}
