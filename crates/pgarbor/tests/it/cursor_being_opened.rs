//! A cursor is listed while its query is opened, and a command in that query cannot close it yet
//! (PG `PortalDefineQuery`, `PortalDrop`). A locking SELECT in a non-volatile function is named by its lock.
//! Recorded from PostgreSQL 18.7 (portals_inflight).
use crate::support::*;
use pgarbor::Database;

#[test]
fn a_cursor_that_is_being_opened_cannot_be_closed_by_its_own_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // A partitioned table evaluates its WHERE clause when the cursor starts, before any row is read.
    execute(&mut s, "CREATE TABLE cl_p (a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE cl_p1 PARTITION OF cl_p FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TABLE cl_p2 PARTITION OF cl_p FOR VALUES FROM (10) TO (20)");
    execute(&mut s, "CREATE FUNCTION cl_run(stmt text, late bool) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN IF NOT late THEN EXECUTE stmt; END IF; RETURN 1; END $$");
    execute(&mut s, "CREATE FUNCTION cl_stab(stmt text, late bool) RETURNS int LANGUAGE sql STABLE AS $$ SELECT cl_run(stmt, late) $$");
    let err = s
        .simple_query("DO $$ DECLARE r refcursor := 'c'; BEGIN OPEN r FOR SELECT * FROM cl_p WHERE a < cl_stab('CLOSE c', false) + 5; END $$")
        .unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("24000", "cannot drop portal \"c\" while it is being set up")
    );
    assert_eq!(seen(&mut s, "SELECT count(*) FROM pg_cursors"), "0");
}

#[test]
fn a_locking_select_opened_by_a_non_volatile_function_is_named_by_its_lock() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cl_t (a int)");
    execute(
        &mut s,
        "CREATE FUNCTION cl_ro_open() RETURNS int LANGUAGE plpgsql STABLE AS $$ DECLARE r refcursor := 'c'; \
         BEGIN OPEN r FOR SELECT * FROM cl_t FOR UPDATE; RETURN 1; END $$",
    );
    let err = s.simple_query("SELECT cl_ro_open()").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("0A000", "SELECT FOR UPDATE is not allowed in a non-volatile function")
    );
}

/// PG makes the portal between the analysis of the query and its planning.
#[test]
fn an_open_that_fails_analysis_takes_no_unnamed_portal_number() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (name, query) in [("f", "SELECT nosuch FROM nowhere"), ("g", "SELECT 1/0 FROM generate_series(1, 1)")] {
        execute(
            &mut s,
            &format!(
                "CREATE FUNCTION {name}() RETURNS text LANGUAGE plpgsql AS $$ DECLARE c refcursor; \
                 BEGIN BEGIN OPEN c FOR {query}; EXCEPTION WHEN OTHERS THEN NULL; END; \
                 OPEN c FOR SELECT 1; RETURN c::text; END $$"
            ),
        );
    }
    assert_eq!(seen(&mut s, "SELECT f()"), "<unnamed portal 1>");
    // A failure in planning comes after the portal.
    assert_eq!(seen(&mut s, "SELECT g()"), "<unnamed portal 3>");
}
