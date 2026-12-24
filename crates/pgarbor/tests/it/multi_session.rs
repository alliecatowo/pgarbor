//! Statements of several sessions in a fixed order, some of which wait for each other. The expected
//! results are PostgreSQL 18.6's.
use crate::support::{seen, session};
use pgarbor::Database;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

/// The statement is still waiting after a while. Its result is that of the next step `(session, "", result)`.
const WAITS: &str = "waits";

struct Peer {
    statements: Sender<String>,
    results: Receiver<String>,
}

/// Run `(session, statement, result)` steps, each session on a thread of its own.
fn run(setup: &str, steps: &[(u8, &str, &str)]) {
    let db = Database::in_memory().expect("database");
    session(&db, "main").simple_query(setup).expect("setup");
    std::thread::scope(|scope| {
        let mut peers: HashMap<u8, Peer> = HashMap::new();
        for (n, (who, sql, expected)) in steps.iter().enumerate() {
            let peer = peers.entry(*who).or_insert_with(|| {
                let (statements, todo) = channel::<String>();
                let (done, results) = channel();
                let db = &db;
                scope.spawn(move || {
                    let mut s = session(db, "main");
                    for sql in todo {
                        if done.send(seen(&mut s, &sql)).is_err() {
                            break;
                        }
                    }
                });
                Peer { statements, results }
            });
            if !sql.is_empty() {
                peer.statements.send(sql.to_string()).expect("session thread");
            }
            let patience = if *expected == WAITS { Duration::from_millis(400) } else { Duration::from_secs(20) };
            let got = peer.results.recv_timeout(patience).unwrap_or_else(|_| WAITS.to_string());
            assert_eq!(got, *expected, "step {n}: session {who}: {sql}");
        }
    });
}

const T: &str = "CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES (1,1),(4,4)";
const DUPLICATE: &str = "23505 duplicate key value violates unique constraint \"t_pkey\"";
const UPDATED: &str = "40001 could not serialize access due to concurrent update";
const RR: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1";
const T_ROWS: &str = "SELECT * FROM t ORDER BY 1, 2";

#[test]
fn a_key_committed_after_the_snapshot_is_a_duplicate() {
    run(T, &[
        (1, RR, "1"),
        (2, "INSERT INTO t VALUES (5,3)", ""),
        (1, "SAVEPOINT a", ""),
        (1, "INSERT INTO t VALUES (5,3)", DUPLICATE),
        (1, "ROLLBACK TO a", ""),
        (1, "UPDATE t SET id = 5 WHERE id = 4", DUPLICATE),
        (1, "ROLLBACK TO a", ""),
        (1, "INSERT INTO t VALUES (5,3) ON CONFLICT DO NOTHING", UPDATED),
        (1, "ROLLBACK TO a", ""),
        (1, "INSERT INTO t VALUES (5,3) ON CONFLICT (id) DO UPDATE SET v = 9", UPDATED),
    ]);
}

#[test]
fn a_key_freed_after_the_snapshot_can_be_used_beside_the_old_row() {
    run(T, &[
        (1, RR, "1"),
        (2, "DELETE FROM t WHERE id = 4", ""),
        (1, "INSERT INTO t VALUES (4,3)", ""),
        (1, "SET enable_seqscan = off; SELECT * FROM t WHERE id = 4 ORDER BY 2", "4|3; 4|4"),
        (1, "DELETE FROM t WHERE id = 4 AND v = 3", ""),
        (1, "INSERT INTO t VALUES (4,30) ON CONFLICT (id) DO UPDATE SET v = 77", ""),
        (1, "SELECT * FROM t WHERE id = 4 ORDER BY 2", "4|4; 4|30"),
        (1, "COMMIT", ""),
        (2, "SET enable_seqscan = off; SELECT * FROM t WHERE id = 4", "4|30"),
        (2, "SET enable_seqscan = on; SELECT * FROM t WHERE id = 4", "4|30"),
    ]);
}

#[test]
fn a_serializable_duplicate_reports_the_dependency_first() {
    let begin = "BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT * FROM t WHERE id = 5";
    let pivot = "40001 could not serialize access due to read/write dependencies among transactions";
    run(T, &[
        (1, begin, ""),
        (2, begin, ""),
        (2, "INSERT INTO t VALUES (5,3); COMMIT", ""),
        (1, "INSERT INTO t VALUES (5,3)", pivot),
    ]);
}

#[test]
fn an_upsert_does_not_hold_the_key_of_the_row_it_waits_for() {
    let upsert = "INSERT INTO t VALUES (4,2) ON CONFLICT (id) DO UPDATE SET v = t.v + excluded.v";
    run(T, &[
        (1, "BEGIN; UPDATE t SET v = 8 WHERE id = 4", ""),
        (2, upsert, WAITS),
        (1, "UPDATE t SET id = 1 WHERE id = 4", DUPLICATE),
        (2, "", ""),
        (1, "ROLLBACK; SELECT * FROM t ORDER BY 1", "1|1; 4|6"),
        // The row moves to another key, or a new row takes the key.
        (1, "BEGIN; UPDATE t SET v = 8 WHERE id = 4", ""),
        (2, upsert, WAITS),
        (1, "UPDATE t SET id = 9 WHERE id = 4; COMMIT", ""),
        (2, "", ""),
        (1, T_ROWS, "1|1; 4|2; 9|8"),
        (1, "BEGIN; UPDATE t SET v = 8 WHERE id = 4", ""),
        (2, upsert, WAITS),
        (1, "DELETE FROM t WHERE id = 4; INSERT INTO t VALUES (4,100); COMMIT", ""),
        (2, "", ""),
        (1, T_ROWS, "1|1; 4|102; 9|8"),
    ]);
}

#[test]
fn an_insert_waits_for_the_writer_of_the_row_with_its_key() {
    for insert in ["INSERT INTO t VALUES (4,2)", "INSERT INTO t VALUES (4,2) ON CONFLICT DO NOTHING"] {
        run(T, &[
            (1, "BEGIN; UPDATE t SET v = 8 WHERE id = 4", ""),
            (2, insert, WAITS),
            (1, "DELETE FROM t WHERE id = 4; COMMIT", ""),
            (2, "", ""),
            (2, T_ROWS, "1|1; 4|2"),
        ]);
    }
    // A row that is only locked decides the insert at once, and a skipped insert keeps no lock.
    run(T, &[
        (1, "BEGIN; SELECT id FROM t WHERE id = 4 FOR UPDATE", "4"),
        (2, "INSERT INTO t VALUES (4,2)", DUPLICATE),
        (2, "BEGIN; INSERT INTO t VALUES (4,2) ON CONFLICT DO NOTHING", ""),
        (1, "DELETE FROM t WHERE id = 4; COMMIT", ""),
    ]);
}

#[test]
fn a_serializable_check_sees_what_was_committed_meanwhile() {
    let setup = "CREATE TABLE p(id int primary key); CREATE TABLE c(p int REFERENCES p); INSERT INTO p VALUES (3); \
                 CREATE TABLE d(u int UNIQUE DEFERRABLE INITIALLY DEFERRED)";
    let begin = "BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT 1";
    run(setup, &[
        (1, begin, "1"),
        (2, begin, "1"),
        (1, "INSERT INTO c VALUES (3); INSERT INTO d VALUES (3); COMMIT", ""),
        (2, "SAVEPOINT a", ""),
        (2, "DELETE FROM p WHERE id = 3", "23503 update or delete on table \"p\" violates foreign key constraint \"c_p_fkey\" on table \"c\""),
        (2, "ROLLBACK TO a", ""),
        (2, "INSERT INTO d VALUES (3)", ""),
        (2, "COMMIT", "23505 duplicate key value violates unique constraint \"d_u_key\""),
    ]);
}

#[test]
fn a_row_lock_calls_a_concurrent_deletion_an_update() {
    let setup = format!("{T}; CREATE TABLE c(t int REFERENCES t)");
    run(&setup, &[
        (1, RR, "1"),
        (2, "DELETE FROM t WHERE id = 1", ""),
        (1, "SAVEPOINT a", ""),
        (1, "SELECT * FROM t WHERE id = 1 FOR UPDATE", UPDATED),
        (1, "ROLLBACK TO a", ""),
        (1, "INSERT INTO c VALUES (1)", UPDATED),
        (1, "ROLLBACK TO a", ""),
        (1, "DELETE FROM t WHERE id = 1", "40001 could not serialize access due to concurrent delete"),
    ]);
}

#[test]
fn a_share_lock_does_not_wait_for_a_waiting_writer() {
    let share = "SELECT v FROM t WHERE id = 1 FOR SHARE";
    run(T, &[
        (1, "BEGIN", ""),
        (3, "BEGIN", ""),
        (1, share, "1"),
        (2, "UPDATE t SET v = 2 WHERE id = 1", WAITS),
        (3, "SELECT v FROM t WHERE id = 1 FOR SHARE NOWAIT", "1"),
        (3, share, "1"),
        // The holder that asks for more goes before the waiting writer.
        (1, "UPDATE t SET v = 3 WHERE id = 1", WAITS),
        (3, "COMMIT", ""),
        (1, "", ""),
        (1, "COMMIT", ""),
        (2, "", ""),
        (2, "SELECT v FROM t WHERE id = 1", "2"),
    ]);
}

#[test]
fn a_transaction_snapshot_holds_for_rows_and_not_for_the_catalog() {
    let setup = "CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES (1,1),(2,2); \
                 CREATE TABLE w(id int, v int); INSERT INTO w SELECT g, g FROM generate_series(1, 500) g; \
                 CREATE TABLE changed(id int primary key, v int); INSERT INTO changed VALUES (1,1); \
                 CREATE TABLE dropped(id int); \
                 CREATE MATERIALIZED VIEW m AS SELECT id FROM t";
    run(setup, &[
        (1, RR, "1"),
        (2, "CREATE TABLE made(id int primary key); INSERT INTO made VALUES (1)", ""),
        (2, "ALTER TABLE t ADD COLUMN b int DEFAULT 7; INSERT INTO t VALUES (3,3,3)", ""),
        (2, "CREATE INDEX w_id ON w(id); ANALYZE w; INSERT INTO w VALUES (1000,1)", ""),
        (2, "ALTER TABLE changed ALTER COLUMN v TYPE text", ""),
        (2, "REFRESH MATERIALIZED VIEW m; DROP TABLE dropped", ""),
        (1, "SELECT * FROM made", ""),
        (1, "SELECT * FROM t ORDER BY id", "1|1|7; 2|2|7"),
        // The new index does not lead to all rows of the snapshot, but it has to be kept up.
        (1, "SELECT * FROM w WHERE id IN (77, 1000)", "77|77"),
        (1, "UPDATE w SET id = 2000 WHERE id = 78", ""),
        (1, "SELECT * FROM w WHERE id IN (78, 2000)", "2000|78"),
        (1, "SELECT * FROM changed", ""),
        (1, "SELECT * FROM m ORDER BY id", "1; 2; 3"),
        // Read as a table, the catalog is as old as the rows.
        (1, "SELECT relname FROM pg_class WHERE relname IN ('made', 'dropped', 'w_id')", "dropped"),
        (1, "UPDATE t SET b = b + 1 WHERE id = 1", ""),
        (1, "INSERT INTO made VALUES (5)", ""),
        (1, "SELECT * FROM made", "5"),
        (1, "SAVEPOINT s", ""),
        (1, "SELECT * FROM dropped", "42P01 relation \"dropped\" does not exist"),
        (1, "ROLLBACK TO s; COMMIT", ""),
        (1, "SET enable_seqscan = off", ""),
        (1, "SELECT * FROM w WHERE id IN (78, 1000, 2000) ORDER BY id", "1000|1; 2000|78"),
        (1, "SELECT * FROM t ORDER BY id", "1|1|8; 2|2|7; 3|3|3"),
        (1, "SELECT * FROM made ORDER BY id", "1; 5"),
    ]);
}

#[test]
fn truncate_empties_a_table_for_older_snapshots() {
    run(T, &[
        (1, RR, "1"),
        (2, "BEGIN; SAVEPOINT s; TRUNCATE t; ROLLBACK TO s; COMMIT", ""),
        (1, "SELECT count(*) FROM t", "2"),
        (1, "COMMIT", ""),
        (1, RR, "1"),
        (2, "BEGIN; TRUNCATE t", ""),
        (1, T_ROWS, WAITS),
        (2, "INSERT INTO t VALUES (1,9); COMMIT", ""),
        (1, "", ""),
        (1, "SELECT * FROM t WHERE id = 1", ""),
        (1, "INSERT INTO t VALUES (7,7)", ""),
        (1, T_ROWS, "7|7"),
        (1, "COMMIT", ""),
        (1, T_ROWS, "1|9; 7|7"),
        // And the one that truncates removes the rows it cannot see.
        (1, RR, "1"),
        (2, "INSERT INTO t VALUES (8,8); UPDATE t SET v = 0 WHERE id = 1", ""),
        (1, "TRUNCATE t; COMMIT", ""),
        (1, T_ROWS, ""),
    ]);
}

#[test]
fn a_statement_starts_again_after_waiting_for_a_catalog_change() {
    run(T, &[
        (1, RR, "1"),
        (2, "BEGIN; ALTER TABLE t ADD COLUMN b int DEFAULT 7", ""),
        (1, T_ROWS, WAITS),
        (2, "COMMIT", ""),
        (1, "", "1|1|7; 4|4|7"),
        (1, "COMMIT", ""),
        (1, RR, "1"),
        (2, "BEGIN; ALTER TABLE t ADD CHECK (v < 10)", ""),
        (1, "INSERT INTO t VALUES (5, 50)", WAITS),
        (2, "COMMIT", ""),
        (1, "", "23514 new row for relation \"t\" violates check constraint \"t_v_check\""),
    ]);
}

#[test]
fn a_procedure_goes_on_after_a_catalog_change_between_its_transactions() {
    let block = "DO $$ DECLARE r record; BEGIN \
                   INSERT INTO t VALUES (5, 5); \
                   FOR r IN SELECT id FROM t ORDER BY id LOOP \
                     COMMIT; \
                     PERFORM pg_advisory_lock(1); \
                     UPDATE t SET v = v + 10 WHERE id = r.id; \
                     EXECUTE 'INSERT INTO t VALUES ($1 + 100, 0)' USING r.id; \
                     PERFORM pg_advisory_unlock(1); \
                   END LOOP; \
                 END $$";
    run(T, &[
        (2, "SELECT pg_advisory_lock(1)", ""),
        (1, block, WAITS),
        (2, "CREATE TABLE other(a int); ALTER TABLE t ADD COLUMN b int DEFAULT 7", ""),
        (2, "SELECT pg_advisory_unlock(1)", "t"),
        (1, "", ""),
        (1, T_ROWS, "1|11|7; 4|14|7; 5|15|7; 101|0|7; 104|0|7; 105|0|7"),
    ]);
}

/// Routines that wait for session 1 between two reads.
const WAITING_ROUTINES: &str = "CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES (1,1),(4,4);
    CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE a int; BEGIN SELECT count(*) INTO a FROM t;
        PERFORM pg_advisory_lock(7); PERFORM pg_advisory_unlock(7); RETURN a || ' ' || (SELECT count(*) FROM t); END $$;
    CREATE FUNCTION g() RETURNS text LANGUAGE plpgsql STABLE AS $$ DECLARE a int; BEGIN SELECT count(*) INTO a FROM t;
        PERFORM pg_advisory_lock(7); PERFORM pg_advisory_unlock(7); RETURN a || ' ' || (SELECT count(*) FROM t); END $$;
    CREATE FUNCTION h() RETURNS bigint LANGUAGE sql AS $$ SELECT pg_advisory_lock(7); SELECT pg_advisory_unlock(7);
        SELECT count(*) FROM t $$";

#[test]
fn every_statement_of_a_volatile_routine_reads_what_is_committed_by_then() {
    run(WAITING_ROUTINES, &[
        (1, "SELECT 1 FROM pg_advisory_lock(7)", "1"),
        (2, "SELECT f() || ', ' || (SELECT count(*) FROM t)", WAITS),
        (1, "INSERT INTO t VALUES (5,5)", ""),
        (1, "SELECT pg_advisory_unlock(7)", "t"),
        // The calling statement keeps its own snapshot.
        (2, "", "2 3, 2"),
        (1, "SELECT 1 FROM pg_advisory_lock(7)", "1"),
        (2, "SELECT h()", WAITS),
        (1, "INSERT INTO t VALUES (6,6)", ""),
        (1, "SELECT pg_advisory_unlock(7)", "t"),
        (2, "", "4"),
        (1, "SELECT 1 FROM pg_advisory_lock(7)", "1"),
        (2, "SELECT g()", WAITS),
        (1, "INSERT INTO t VALUES (7,7)", ""),
        (1, "SELECT pg_advisory_unlock(7)", "t"),
        (2, "", "4 4"),
        (1, "SELECT 1 FROM pg_advisory_lock(7)", "1"),
        (2, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT f()", WAITS),
        (1, "INSERT INTO t VALUES (8,8)", ""),
        (1, "SELECT pg_advisory_unlock(7)", "t"),
        (2, "", "5 5"),
    ]);
}

#[test]
fn a_routine_uses_tables_created_and_changed_while_it_waited() {
    run("CREATE TABLE t(id int primary key, v int); INSERT INTO t VALUES (1,1)", &[
        (1, "SELECT 1 FROM pg_advisory_lock(7)", "1"),
        (2, "DO $$ BEGIN COMMIT; PERFORM pg_advisory_lock(7); INSERT INTO made VALUES (1); UPDATE t SET w = 2; END $$", WAITS),
        (1, "CREATE TABLE made(a int); ALTER TABLE t ADD w int", ""),
        (1, "SELECT pg_advisory_unlock(7)", "t"),
        (2, "", ""),
        (1, "SELECT a, id, v, w FROM made, t", "1|1|1|2"),
        // The table lock is waited for by the statement itself, after a COMMIT that cannot be repeated.
        (1, "BEGIN; ALTER TABLE t DROP v", ""),
        (2, "DO $$ BEGIN COMMIT; INSERT INTO made VALUES (2); COMMIT; INSERT INTO t VALUES (2, 3); END $$", WAITS),
        (1, "COMMIT", ""),
        (2, "", ""),
        (1, "SELECT (SELECT count(*) FROM made), id, w FROM t WHERE id = 2", "2|2|3"),
    ]);
}

#[test]
fn looking_a_unique_key_up_to_write_it_is_no_read() {
    const SETUP: &str = "CREATE TABLE invoice(year int, number int, PRIMARY KEY (year, number));
        INSERT INTO invoice VALUES (2016,1),(2016,2)";
    const LAST: &str = "SELECT max(number) FROM invoice WHERE year = 2016";
    const BEGIN: &str = "BEGIN ISOLATION LEVEL SERIALIZABLE";
    const INSERT: &str = "INSERT INTO invoice VALUES (2016,3)";
    // Session 1 only writes, so session 2 can be the one that ran first: its key is just taken.
    run(SETUP, &[
        (1, BEGIN, ""),
        (2, BEGIN, ""),
        (2, LAST, "2"),
        (1, INSERT, ""),
        (2, INSERT, WAITS),
        (1, "COMMIT", ""),
        (2, "", "23505 duplicate key value violates unique constraint \"invoice_pkey\""),
    ]);
    // With both reading first neither order explains the result.
    run(SETUP, &[
        (1, BEGIN, ""),
        (2, BEGIN, ""),
        (1, LAST, "2"),
        (2, LAST, "2"),
        (1, INSERT, ""),
        (2, INSERT, WAITS),
        (1, "COMMIT", ""),
        (2, "", "40001 could not serialize access due to read/write dependencies among transactions"),
    ]);
}

const POINTS: &str = "CREATE TABLE g(id int, p point); CREATE INDEX ON g USING gist(p);
    INSERT INTO g SELECT n, point(n*10,n*10) FROM generate_series(1,2000) n; INSERT INTO g VALUES (0, NULL)";
const ITEMS: &str = "CREATE TABLE g(a int[]); INSERT INTO g SELECT array[n % 800] FROM generate_series(1,8000) n;
    CREATE INDEX gi ON g USING gin(a)";
const SERIAL: &str = "BEGIN ISOLATION LEVEL SERIALIZABLE; SET LOCAL enable_seqscan = off";
const PIVOT: &str = "40001 could not serialize access due to read/write dependencies among transactions";

#[test]
fn gist_searches_and_keys_that_are_apart_do_not_conflict() {
    run(POINTS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE p >> point(19950,0)", "5"),
        (2, "SELECT count(*) FROM g WHERE p << point(50,0)", "4"),
        (1, "INSERT INTO g VALUES (30, point(30000,30000))", ""),
        (2, "INSERT INTO g VALUES (31, point(10,10))", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", ""),
    ]);
}

#[test]
fn a_gist_search_conflicts_with_a_key_stored_before_it() {
    run(POINTS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "INSERT INTO g VALUES (30, point(20,20))", ""),
        (2, "SELECT count(*) FROM g WHERE p << point(50,0)", "4"),
        (1, "SELECT count(*) FROM g WHERE p >> point(19950,0)", "5"),
        (2, "INSERT INTO g VALUES (31, point(50000,50000))", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", PIVOT),
    ]);
}

#[test]
fn a_gist_search_reads_only_the_rows_it_finds() {
    run(POINTS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE p << point(30,0)", "2"),
        (2, "SELECT count(*) FROM g WHERE p >> point(19980,0)", "2"),
        (1, "UPDATE g SET id = 0 WHERE p ~= point(19990,19990)", ""),
        (2, "UPDATE g SET id = 0 WHERE p ~= point(5000,5000)", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", ""),
    ]);
}

#[test]
fn gist_searches_for_null_and_by_containment_conflict() {
    run(POINTS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE p IS NULL", "1"),
        (2, "SELECT count(*) FROM g WHERE p <@ box(point(19950,19950),point(19990,19990))", "5"),
        (1, "INSERT INTO g VALUES (1,point(19960,19960))", ""),
        (2, "INSERT INTO g VALUES (2,NULL)", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", PIVOT),
    ]);
}

#[test]
fn an_spgist_search_conflicts_with_keys_it_would_find() {
    run(&POINTS.replace("gist", "spgist"), &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE p >> point(19950,0)", "5"),
        (2, "SELECT count(*) FROM g WHERE p << point(50,0)", "4"),
        (1, "INSERT INTO g VALUES (30, point(10,10))", ""),
        (2, "INSERT INTO g VALUES (31, point(30000,30000))", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", PIVOT),
    ]);
}

#[test]
fn a_key_stored_after_the_conflicting_commit_fails_at_once() {
    run(POINTS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE p >> point(19950,0)", "5"),
        (2, "SELECT count(*) FROM g WHERE p << point(50,0)", "4"),
        (1, "INSERT INTO g VALUES (30, point(10,10))", ""),
        (1, "COMMIT", ""),
        (2, "INSERT INTO g VALUES (31, point(30000,30000))", PIVOT),
        (2, "COMMIT", ""),
    ]);
}

#[test]
fn every_gin_search_reads_the_pending_list() {
    // With `fastupdate` a new row may hold any item until the list is merged.
    run(ITEMS, &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE a @> array[2]", "10"),
        (2, "SELECT count(*) FROM g WHERE a @> array[3]", "10"),
        (1, "INSERT INTO g VALUES (array[500])", ""),
        (2, "INSERT INTO g VALUES (array[600])", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", PIVOT),
    ]);
    run(&format!("{ITEMS}; ALTER INDEX gi SET (fastupdate = off)"), &[
        (1, SERIAL, ""),
        (2, SERIAL, ""),
        (1, "SELECT count(*) FROM g WHERE a @> array[2]", "10"),
        (2, "SELECT count(*) FROM g WHERE a @> array[3]", "10"),
        (1, "INSERT INTO g VALUES (array[900])", ""),
        (2, "INSERT INTO g VALUES (array[901])", ""),
        (1, "COMMIT", ""),
        (2, "COMMIT", ""),
    ]);
}

#[test]
fn ddl_under_a_transaction_snapshot_reads_the_latest_rows() {
    let setup = "CREATE TABLE t(a int primary key, b int); INSERT INTO t VALUES (1,1),(2,2),(3,3); \
                 CREATE TABLE u(a int, b int); INSERT INTO u VALUES (1,1)";
    run(setup, &[
        (1, RR, "1"),
        (2, "DELETE FROM t WHERE a = 1; UPDATE t SET b = 20 WHERE a = 2; INSERT INTO t VALUES (4,4)", ""),
        (2, "INSERT INTO u VALUES (2,2)", ""),
        // An index gets every row, and the transaction still sees its own snapshot's.
        (1, "CREATE INDEX ON u(a)", ""),
        (1, "SELECT * FROM u ORDER BY a", "1|1"),
        (1, "SAVEPOINT s", ""),
        (1, "ALTER TABLE t ALTER COLUMN b TYPE bigint", ""),
        (1, "SELECT * FROM t ORDER BY a", "2|20; 3|3; 4|4"),
        (1, "ROLLBACK TO s", ""),
        (1, "SELECT * FROM t ORDER BY a", "1|1; 2|2; 3|3"),
        (1, "ALTER TABLE t ALTER COLUMN b TYPE bigint", ""),
        (1, "SELECT * FROM t ORDER BY a", "2|20; 3|3; 4|4"),
        (1, "COMMIT", ""),
        (2, "SELECT * FROM t ORDER BY a", "2|20; 3|3; 4|4"),
        (2, "SET enable_seqscan = off; SELECT * FROM u WHERE a = 2", "2|2"),
    ]);
}

#[test]
fn catalog_tables_show_own_ddl_and_not_what_others_committed_since() {
    let setup = "CREATE TABLE dropped_by_me(i int); CREATE TABLE dropped_by_them(i int)";
    run(setup, &[
        (1, RR, "1"),
        (2, "CREATE TABLE theirs(i int); DROP TABLE dropped_by_them", ""),
        (1, "CREATE TABLE mine(i int); DROP TABLE dropped_by_me", ""),
        (1, "SELECT relname FROM pg_class WHERE relname IN ('mine','theirs','dropped_by_me','dropped_by_them') ORDER BY 1",
         "dropped_by_them; mine"),
    ]);
}

#[test]
fn a_drop_that_waited_for_a_writer_leaves_no_rows_behind() {
    let setup = "CREATE TABLE t(a int primary key); CREATE TABLE u(a int primary key)";
    run(setup, &[
        (1, RR, "1"),
        (2, "BEGIN; INSERT INTO t VALUES (1); INSERT INTO u VALUES (1)", ""),
        (1, "DROP TABLE t", WAITS),
        (2, "COMMIT", ""),
        (1, "", ""),
        (1, "COMMIT", ""),
        (2, "BEGIN; INSERT INTO u VALUES (2)", ""),
        (1, "DROP TABLE u", WAITS),
        (2, "COMMIT", ""),
        (1, "", ""),
        // New tables, wherever their OIDs come from, are empty and can be written.
        (1, "CREATE TABLE t(a int primary key); CREATE TABLE u(a int primary key)", ""),
        (1, "INSERT INTO t VALUES (1); INSERT INTO u VALUES (1), (2)", ""),
        (2, "SELECT count(*) FROM t", "1"),
    ]);
}

#[test]
fn a_concurrent_index_drop_removes_the_index_it_found_when_a_same_name_index_appears_earlier_in_the_path() {
    // PostgreSQL 18.6: the index is found by name once, then dropped by its OID, so an index of the same name in
    // a schema earlier on the search path, made while the drop waits, is left alone.
    let setup = "CREATE SCHEMA s1212; CREATE TABLE public.t212 (id int); INSERT INTO public.t212 VALUES (1); \
                 CREATE INDEX ix212 ON public.t212 (id); CREATE TABLE s1212.t212b (id int)";
    run(setup, &[
        (2, "BEGIN; SELECT count(*) FROM public.t212", "1"),
        (1, "SET search_path = s1212, public", ""),
        (1, "DROP INDEX CONCURRENTLY ix212", WAITS),
        (3, "CREATE INDEX ix212 ON s1212.t212b (id)", ""),
        (2, "COMMIT", ""),
        (1, "", ""),
        (3, "SELECT schemaname || '|' || indexname FROM pg_indexes WHERE indexname = 'ix212'", "s1212|ix212"),
    ]);
}
