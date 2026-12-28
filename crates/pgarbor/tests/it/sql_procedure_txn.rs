//! Transaction control inside procedures and DO blocks.
use pgarbor::{Database, SessionOptions};

#[test]
fn commit_is_refused_inside_exception_blocks_and_transaction_blocks() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let in_handler = "DO $$ BEGIN BEGIN COMMIT; EXCEPTION WHEN division_by_zero THEN NULL; END; END $$";
    let err = s.simple_query(in_handler).expect_err("subtransaction is active");
    assert_eq!(err.sqlstate.code(), "2D000");
    assert_eq!(err.message, "cannot commit while a subtransaction is active");
    s.simple_query("BEGIN").expect("begin");
    let err = s.simple_query("DO $$ BEGIN COMMIT; END $$").expect_err("atomic context");
    assert_eq!(err.message, "invalid transaction termination");
}

#[test]
fn commit_is_refused_in_a_query_loop_that_changes_data() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t (a int)").expect("table");
    s.simple_query("INSERT INTO t VALUES (1)").expect("row");
    for query in [
        "WITH d AS (INSERT INTO t VALUES (2) RETURNING a) SELECT * FROM d",
        "WITH d AS (SELECT 1) UPDATE t SET a = 2 RETURNING a",
        "EXECUTE 'UPDATE t SET a = 3 RETURNING a'",
    ] {
        let block = format!("DO $do$ DECLARE r record; BEGIN FOR r IN {query} LOOP COMMIT; END LOOP; END $do$");
        let err = s.simple_query(&block).expect_err("loop portal writes");
        assert_eq!(err.message, "cannot perform transaction commands inside a cursor loop that is not read-only");
    }
    s.simple_query("DO $do$ DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT 1' LOOP COMMIT; END LOOP; END $do$")
        .expect("read-only loop");
    let cursor = "DO $do$ DECLARE c CURSOR FOR WITH d AS (INSERT INTO t VALUES (4) RETURNING a) SELECT * FROM d; \
                  BEGIN FOR r IN c LOOP COMMIT; END LOOP; END $do$";
    let _err = s.simple_query(cursor).expect_err("cursor loop portal writes");
}

#[test]
fn set_transaction_runs_after_commit_until_the_first_query() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("DO $$ BEGIN COMMIT; SET TRANSACTION ISOLATION LEVEL serializable; END $$")
        .expect("no query has run");
    let late = "DO $$ DECLARE n int; BEGIN COMMIT; SELECT count(*) INTO n FROM pg_class; \
                SET TRANSACTION ISOLATION LEVEL serializable; END $$";
    let err = s.simple_query(late).expect_err("a query has run");
    assert_eq!(err.sqlstate.code(), "25001");
}

#[test]
fn commit_is_refused_in_a_loop_over_a_data_changing_with_query() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t (a int)").expect("table");
    let block = "DO $$ DECLARE r record; BEGIN FOR r IN WITH d AS (INSERT INTO t VALUES (1) RETURNING a) \
                 SELECT * FROM d LOOP COMMIT; END LOOP; END $$";
    let err = s.simple_query(block).expect_err("loop portal writes");
    assert_eq!(err.message, "cannot perform transaction commands inside a cursor loop that is not read-only");
}

#[test]
fn dynamic_execute_runs_nested_call_and_do_atomically() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t (a int)").expect("table");
    s.simple_query("CREATE PROCEDURE child() LANGUAGE plpgsql AS 'BEGIN INSERT INTO t VALUES (2); COMMIT; END'")
        .expect("child");
    s.simple_query(
        "CREATE PROCEDURE parent(q text) LANGUAGE plpgsql AS \
         $$BEGIN INSERT INTO t VALUES (1); EXECUTE q; END$$",
    )
    .expect("parent");
    for call in ["CALL parent('CALL child()')", "CALL parent('DO $x$ BEGIN COMMIT; END $x$')"] {
        let err = s.simple_query(call).expect_err("dynamic SQL is atomic");
        assert_eq!(err.sqlstate.code(), "2D000", "{call}");
        assert_eq!(err.message, "invalid transaction termination");
    }
    // Nothing was committed on the way, and a static CALL may still commit.
    s.simple_query("DO $$ BEGIN ASSERT (SELECT count(*) FROM t) = 0; CALL child(); END $$").expect("static call");
}

#[test]
fn a_transaction_boundary_ends_the_local_role_and_search_path_of_a_procedure() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE ROLE limited").expect("role");
    s.simple_query("CREATE TABLE secret (a int)").expect("table");
    s.simple_query("CREATE SCHEMA other").expect("schema");
    s.simple_query(
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ \
         DECLARE login name := current_user; path text := current_setting('search_path'); \
         BEGIN \
           FOR i IN 1..2 LOOP \
             SET LOCAL ROLE limited; \
             SET LOCAL search_path = other; \
             ASSERT current_user = 'limited', 'role not set'; \
             IF i = 1 THEN COMMIT; ELSE ROLLBACK; END IF; \
             ASSERT current_user = login, 'role survived the boundary'; \
             ASSERT current_setting('search_path') = path, 'path survived the boundary'; \
             INSERT INTO secret VALUES (i); \
           END LOOP; \
           SET ROLE limited; \
           COMMIT; \
           ASSERT current_user = 'limited', 'session role lost'; \
           RESET ROLE; \
         END $$",
    )
    .expect("procedure");
    s.simple_query("CALL p()").expect("call");
}

/// Observed on PostgreSQL 18.6: the portal of a read-only cursor loop outlives COMMIT and ROLLBACK
/// (PG `HoldPinnedPortals`), and `WHERE CURRENT OF` it no longer names a row.
#[test]
fn a_bound_cursor_loop_keeps_its_cursor_across_commit_and_rollback() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for sql in [
        "CREATE TABLE t (a int)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE TABLE log (a int, step text)",
        // Opening another cursor in the new transaction must leave the loop's cursor alone.
        "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ DECLARE c CURSOR FOR SELECT a FROM t ORDER BY a; \
         e CURSOR FOR SELECT 1 AS one; \
         BEGIN FOR r IN c LOOP INSERT INTO log VALUES (r.a, 'commit'); COMMIT; ROLLBACK; \
         FOR i IN e LOOP INSERT INTO log VALUES (r.a, 'open'); END LOOP; END LOOP; END $$",
        "CALL p()",
        // FETCH in the body goes on from the loop's place.
        "CREATE PROCEDURE f() LANGUAGE plpgsql AS $$ DECLARE d CURSOR FOR SELECT a FROM t ORDER BY a; x int; \
         BEGIN FOR r IN d LOOP COMMIT; FETCH d INTO x; INSERT INTO log VALUES (x, 'fetch ' || r.a); \
         END LOOP; END $$",
        "CALL f()",
        // The expected rows, as a block that raises when they differ.
        "DO $$ BEGIN ASSERT (SELECT array_agg(a || ' ' || step ORDER BY a, step) FROM log WHERE a IS NOT NULL) \
         = ARRAY['1 commit', '1 open', '2 commit', '2 fetch 1', '2 open', '3 commit', '3 open']; \
         ASSERT (SELECT step FROM log WHERE a IS NULL) = 'fetch 3'; END $$",
        "CREATE PROCEDURE cur() LANGUAGE plpgsql AS $$ DECLARE c CURSOR FOR SELECT a FROM t; \
         BEGIN FOR r IN c LOOP COMMIT; UPDATE t SET a = a WHERE CURRENT OF c; END LOOP; END $$",
    ] {
        s.simple_query(sql).expect(sql);
    }
    let err = s.simple_query("CALL cur()").expect_err("held cursor");
    assert_eq!(err.sqlstate.code(), "24000");
    assert!(err.message.ends_with("is held from a previous transaction"), "{}", err.message);
}

#[test]
fn a_loop_body_cannot_close_the_cursor_it_reads() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t (a int)").expect("table");
    // Refused at once, also when the loop is left before it would read again.
    let block = "DO $do$ DECLARE c CURSOR FOR SELECT 1; BEGIN FOR r IN c LOOP CLOSE c; EXIT; END LOOP; END $do$";
    let err = s.simple_query(block).expect_err("pinned cursor");
    assert_eq!(err.sqlstate.code(), "24000", "{}", err.message);
    assert!(err.message.starts_with("cannot drop pinned portal \"<unnamed portal "), "{}", err.message);
    // A caught refusal leaves the loop its cursor, and the loop's own end closes it.
    s.simple_query(
        "DO $do$ DECLARE c CURSOR FOR SELECT g FROM generate_series(1, 3) g; BEGIN FOR r IN c LOOP
           BEGIN CLOSE c; EXCEPTION WHEN invalid_cursor_state THEN INSERT INTO t VALUES (r.g); END;
         END LOOP;
         IF (SELECT sum(a) FROM t) <> 6 THEN RAISE 'rows were lost'; END IF; END $do$",
    )
    .expect("loop goes on");
}
