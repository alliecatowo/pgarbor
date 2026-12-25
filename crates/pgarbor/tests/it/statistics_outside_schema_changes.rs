//! ANALYZE and VACUUM wait only for the table concerned, as in PostgreSQL 18.7: new statistics are no change
//! of the schema.
use crate::support;
use pgarbor::Database;
use support::{execute, rows, session};

fn same(s: &mut pgarbor::Session, query: &str, expected: &str) {
    assert_eq!(format!("{:?}", rows(s, query)), format!("{:?}", rows(s, expected)), "{query}");
}

const SIZE: &str = "SELECT reltuples::int8 FROM pg_class WHERE relname = 'y'";
const COLUMNS: &str = "SELECT count(*) FROM pg_stats WHERE tablename = 'y'";

#[test]
fn analyze_does_not_wait_for_a_schema_change_of_another_table() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut h = session(&db, "main");
    let (a, h) = (&mut a, &mut h);
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y SELECT generate_series(1, 100)");
    execute(a, "SET lock_timeout = '3s'");
    execute(h, "BEGIN");
    execute(h, "CREATE TABLE held(i int)");
    for command in ["ANALYZE y", "VACUUM y", "ANALYZE (SKIP_LOCKED) y", "VACUUM (ANALYZE, SKIP_LOCKED) y"] {
        execute(a, command);
    }
    same(a, SIZE, "SELECT 100::int8");
    same(a, COLUMNS, "SELECT 1::int8");
    same(h, SIZE, "SELECT 100::int8");
    execute(h, "COMMIT");
    same(a, SIZE, "SELECT 100::int8");
}

#[test]
fn analyze_is_no_concurrent_change_for_a_statement_of_another_transaction() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    let (a, b) = (&mut a, &mut b);
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "CREATE TABLE z(a int)");
    execute(a, "INSERT INTO y VALUES (1), (2), (3)");
    for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        execute(b, &format!("BEGIN ISOLATION LEVEL {isolation}"));
        execute(b, "CREATE TABLE made(i int)");
        execute(a, "ANALYZE y");
        execute(b, "INSERT INTO z VALUES (1)");
        execute(b, "CREATE INDEX ON z(a)");
        execute(b, "ROLLBACK");
    }
}

#[test]
fn statistics_of_a_transaction_go_when_it_rolls_back() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let a = &mut a;
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y VALUES (1), (2), (3)");
    execute(a, "ANALYZE y");
    execute(a, "BEGIN");
    execute(a, "INSERT INTO y VALUES (4)");
    execute(a, "ANALYZE y");
    same(a, SIZE, "SELECT 4::int8");
    execute(a, "ROLLBACK");
    same(a, SIZE, "SELECT 3::int8");
    execute(a, "BEGIN");
    execute(a, "DROP TABLE y");
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y VALUES (1)");
    execute(a, "ANALYZE y");
    same(a, SIZE, "SELECT 1::int8");
    execute(a, "ROLLBACK");
    same(a, SIZE, "SELECT 3::int8");
    same(a, COLUMNS, "SELECT 1::int8");
}

#[test]
fn an_index_built_after_an_analyze_it_waited_for_keeps_the_column_statistics() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    let (a, b) = (&mut a, &mut b);
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y SELECT generate_series(1, 50)");
    execute(a, "PREPARE q AS SELECT * FROM y WHERE a > $1");
    execute(a, "EXECUTE q(0)");
    execute(b, "ANALYZE y");
    execute(a, "CREATE INDEX ON y(a)");
    execute(a, "EXECUTE q(0)");
    same(a, SIZE, "SELECT 50::int8");
    same(a, COLUMNS, "SELECT 1::int8");
    execute(b, "DROP TABLE y");
    same(a, COLUMNS, "SELECT 0::int8");
}

#[test]
fn statistics_survive_a_reopen() {
    let path = std::env::temp_dir().join(format!("pgarbor-statistics-{}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let db = Database::open_or_create(&path, Default::default()).unwrap();
        let mut a = session(&db, "main");
        execute(&mut a, "CREATE TABLE y(a int)");
        execute(&mut a, "INSERT INTO y VALUES (1), (2)");
        execute(&mut a, "ANALYZE y");
    }
    {
        let db = Database::open_or_create(&path, Default::default()).unwrap();
        let mut a = session(&db, "main");
        same(&mut a, SIZE, "SELECT 2::int8");
        same(&mut a, COLUMNS, "SELECT 1::int8");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn analyze_is_no_difference_between_branches() {
    let db = Database::in_memory().unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE y(a int)");
    execute(&mut main, "INSERT INTO y VALUES (1), (2)");
    db.create_branch("child", "main").unwrap();
    execute(&mut session(&db, "child"), "ANALYZE y");
    let report = db.compare_branches("child", "main").unwrap();
    assert!(report.identical, "{:?}", report.spaces);
    // The branch has statistics of its own.
    same(&mut session(&db, "child"), COLUMNS, "SELECT 1::int8");
    same(&mut main, COLUMNS, "SELECT 0::int8");
}

#[test]
fn analyze_again_of_a_column_with_nan() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let a = &mut a;
    execute(a, "CREATE TABLE y(a float8)");
    execute(a, "INSERT INTO y VALUES ('NaN'), ('NaN'), (1), (2)");
    execute(a, "ANALYZE y");
    execute(a, "ANALYZE y");
    execute(a, "VACUUM ANALYZE y");
    same(a, SIZE, "SELECT 4::int8");
}

#[test]
fn vacuum_leaves_a_stale_flag_of_pg_class_to_a_later_run_while_the_schema_is_locked() {
    const FLAGS: &str = "SELECT relhasindex FROM pg_class WHERE relname = 'y'";
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut h = session(&db, "main");
    let (a, h) = (&mut a, &mut h);
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "CREATE INDEX y_a ON y(a)");
    execute(a, "DROP INDEX y_a");
    execute(a, "SET lock_timeout = '3s'");
    same(a, FLAGS, "SELECT true");
    execute(h, "BEGIN");
    execute(h, "CREATE TABLE held(i int)");
    execute(a, "ANALYZE y");
    execute(a, "VACUUM y");
    execute(h, "COMMIT");
    execute(a, "VACUUM y");
    same(a, FLAGS, "SELECT false");
}

#[test]
fn vacuum_leaves_datfrozenxid_to_a_later_run_while_the_schema_is_locked() {
    const MOVED: &str = "SELECT age(datfrozenxid) < 3 FROM pg_database WHERE datname = current_database()";
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut h = session(&db, "main");
    let (a, h) = (&mut a, &mut h);
    execute(a, "CREATE TABLE y(a int)");
    for i in 0..5 {
        execute(a, &format!("INSERT INTO y VALUES ({i})"));
    }
    execute(a, "SET lock_timeout = '3s'");
    execute(h, "BEGIN");
    execute(h, "CREATE TABLE held(i int)");
    execute(a, "VACUUM (FREEZE)");
    execute(h, "ROLLBACK");
    same(a, MOVED, "SELECT false");
    execute(a, "VACUUM (FREEZE)");
    same(a, MOVED, "SELECT true");
}

const BOTH: &str = "SELECT reltuples::int8, (SELECT count(*) FROM pg_stats WHERE tablename = 'y')
    FROM pg_class WHERE relname = 'y'";

/// PostgreSQL 18.7: the command waits for the ANALYZE, which keeps its column statistics.
#[test]
fn a_command_that_waited_for_an_analyze_changes_what_it_committed() {
    for (command, expected) in [
        ("CREATE INDEX ON y(a)", "SELECT 1000::int8, 2::int8"),
        ("ALTER TABLE y ADD PRIMARY KEY (a)", "SELECT 1000::int8, 2::int8"),
        ("TRUNCATE y", "SELECT -1::int8, 2::int8"),
    ] {
        let db = Database::in_memory().unwrap();
        let mut a = session(&db, "main");
        execute(&mut a, "CREATE TABLE y(a int, b int)");
        execute(&mut a, "INSERT INTO y SELECT g, g % 5 FROM generate_series(1, 1000) g");
        execute(&mut a, "BEGIN");
        execute(&mut a, "ANALYZE y");
        std::thread::scope(|scope| {
            let waits = scope.spawn(|| execute(&mut session(&db, "main"), command));
            std::thread::sleep(std::time::Duration::from_millis(300));
            execute(&mut a, "COMMIT");
            waits.join().unwrap();
        });
        same(&mut a, BOTH, expected);
    }
}

/// PostgreSQL 18.7: a transaction that analyzed one table sees what others commit about another.
#[test]
fn a_transaction_that_wrote_statistics_sees_those_others_commit() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    let (a, b) = (&mut a, &mut b);
    execute(a, "CREATE TABLE u(a int)");
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y SELECT generate_series(1, 500)");
    execute(a, "BEGIN");
    execute(a, "ANALYZE u");
    same(a, SIZE, "SELECT -1::int8");
    execute(b, "ANALYZE y");
    same(a, SIZE, "SELECT 500::int8");
    same(a, COLUMNS, "SELECT 1::int8");
    execute(a, "CREATE INDEX ON y(a)");
    execute(a, "COMMIT");
    same(b, SIZE, "SELECT 500::int8");
    same(b, COLUMNS, "SELECT 1::int8");
}

/// PostgreSQL 18.7: indexes built at the same time both keep their size.
#[test]
fn indexes_built_at_the_same_time_both_keep_their_size() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    let (a, b) = (&mut a, &mut b);
    execute(a, "CREATE TABLE y(a int)");
    execute(a, "INSERT INTO y SELECT generate_series(1, 20000)");
    execute(a, "BEGIN");
    execute(a, "CREATE INDEX i1 ON y(a)");
    execute(b, "BEGIN");
    execute(b, "CREATE INDEX i2 ON y(a)");
    execute(b, "COMMIT");
    execute(a, "COMMIT");
    let sizes = "SELECT reltuples::int8 FROM pg_class WHERE relname IN ('i1', 'i2') ORDER BY relname";
    same(a, sizes, "VALUES (20000::int8), (20000::int8)");
    execute(a, "DROP INDEX i2");
    execute(a, "TRUNCATE y");
    same(a, sizes, "VALUES (-1::int8)");
}

/// PostgreSQL 18.7: the in-place update of a catalog row waits for a GRANT that is changing the row.
#[test]
fn analyze_and_vacuum_wait_for_an_uncommitted_grant_on_the_row_they_update() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE y(a int)");
    execute(&mut a, "CREATE ROLE reader");
    for (grant, command) in [
        ("GRANT SELECT ON y TO reader", "ANALYZE y"),
        ("GRANT TEMP ON DATABASE postgres TO reader", "VACUUM (FREEZE)"),
    ] {
        execute(&mut a, "BEGIN");
        execute(&mut a, grant);
        std::thread::scope(|scope| {
            let waits = scope.spawn(|| execute(&mut session(&db, "main"), command));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!waits.is_finished(), "{command}");
            execute(&mut a, "COMMIT");
            waits.join().unwrap();
        });
    }
}
