//! Commands on partitioned tables next to other sessions (PostgreSQL's isolation specs
//! `partition-drop-index-locking`, `partition-concurrent-attach` and `detach-partition-concurrently-*`).
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn database(setup: &str) -> Arc<Database> {
    let db = Database::in_memory().expect("database");
    run(&mut session(&db), setup).expect("setup");
    Arc::new(db)
}

fn texts(values: &[&str]) -> Result<Vec<String>, String> {
    Ok(values.iter().map(|v| v.to_string()).collect())
}

/// The rows of the last statement of `sql`, columns joined with `|`; the message if it fails.
fn run(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    let outputs = s.simple_query(sql).map_err(|e| e.message.clone())?;
    Ok(match outputs.into_iter().last().map(|o| o.result) {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(|d| d.as_str().map_or_else(|| format!("{d:?}"), str::to_string)).collect::<Vec<_>>().join("|"))
            .collect(),
        _ => Vec::new(),
    })
}

/// Run `sql` in a session of its own. Sessions are not `Send`, so that is made on the thread.
fn start(db: &Arc<Database>, sql: &'static str) -> JoinHandle<Result<Vec<String>, String>> {
    let db = Arc::clone(db);
    std::thread::spawn(move || run(&mut session(&db), sql))
}

/// Wait until some session waits for a lock.
fn until_blocked(s: &mut Session) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while run(s, "SELECT 'waits' FROM pg_locks WHERE NOT granted LIMIT 1").expect("pg_locks").is_empty() {
        assert!(Instant::now() < deadline, "nobody waits for a lock");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn dropping_a_partitioned_index_locks_the_tables_before_their_indexes() {
    let db = database(
        "CREATE TABLE p (id int) PARTITION BY RANGE (id); \
         CREATE TABLE sub PARTITION OF p FOR VALUES FROM (1) TO (100) PARTITION BY RANGE (id); \
         CREATE TABLE leaf PARTITION OF sub FOR VALUES FROM (1) TO (100); \
         CREATE INDEX p_idx ON p (id)",
    );
    let mut reader = session(&db);
    run(&mut reader, "BEGIN; LOCK TABLE leaf IN ACCESS SHARE MODE").expect("reader");
    let dropping = start(&db, "DROP INDEX p_idx");
    until_blocked(&mut session(&db));
    let locks = "SELECT c.relname::text, l.granted::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                 WHERE l.mode = 'AccessExclusiveLock' ORDER BY 1";
    // No lock on the indexes of the partitions: the reader can still open them.
    assert_eq!(run(&mut session(&db), locks), Ok(["leaf|false", "p|true", "p_idx|true", "sub|true"].map(String::from).to_vec()));
    assert_eq!(run(&mut reader, "SET lock_timeout = '1s'; SELECT id FROM leaf"), Ok(vec![]));
    run(&mut reader, "COMMIT").expect("commit");
    assert_eq!(dropping.join().expect("thread"), Ok(vec![]));
}

/// `tpart` of PostgreSQL's `partition-concurrent-attach`, with rows waiting in `p2`.
const DEFAULT_TREE: &str = "CREATE TABLE p (i int, j text) PARTITION BY RANGE (i); \
     CREATE TABLE p2 (LIKE p); \
     CREATE TABLE d (j text, i int) PARTITION BY LIST (j); \
     CREATE TABLE dd PARTITION OF d DEFAULT; \
     ALTER TABLE p ATTACH PARTITION d DEFAULT; \
     INSERT INTO p2 VALUES (110, 'x')";

#[test]
fn a_row_routed_to_the_default_partition_waits_for_an_attach_and_fails() {
    for insert in ["INSERT INTO p VALUES (120, 'y')", "INSERT INTO d (i, j) VALUES (120, 'y')"] {
        let db = database(DEFAULT_TREE);
        let mut attaching = session(&db);
        run(&mut attaching, "BEGIN; ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (100) TO (200)").expect("attach");
        let inserting = start(&db, insert);
        until_blocked(&mut session(&db));
        run(&mut attaching, "COMMIT").expect("commit");
        let error = "new row for relation \"d\" violates partition constraint";
        assert_eq!(inserting.join().expect("thread"), Err(error.to_string()), "{insert}");
        assert_eq!(run(&mut attaching, "SELECT i::text FROM p"), Ok(vec!["110".to_string()]));
    }
}

#[test]
fn attaching_waits_for_rows_routed_to_the_default_partition() {
    let db = database(DEFAULT_TREE);
    let mut inserting = session(&db);
    run(&mut inserting, "BEGIN; INSERT INTO p VALUES (120, 'y')").expect("insert");
    let attaching = start(&db, "ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (100) TO (200)");
    until_blocked(&mut session(&db));
    run(&mut inserting, "COMMIT").expect("commit");
    let error = "updated partition constraint for default partition \"dd\" would be violated by some row";
    assert_eq!(attaching.join().expect("thread"), Err(error.to_string()));
}

#[test]
fn a_partition_gets_entries_in_an_index_made_while_the_insert_waited() {
    let db = database("CREATE TABLE p (a int) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)");
    let mut indexing = session(&db);
    run(&mut indexing, "BEGIN; CREATE UNIQUE INDEX ON p1 (a)").expect("index");
    let inserting = start(&db, "INSERT INTO p VALUES (1)");
    until_blocked(&mut session(&db));
    run(&mut indexing, "COMMIT").expect("commit");
    assert_eq!(inserting.join().expect("thread"), Ok(vec![]));
    let error = "duplicate key value violates unique constraint \"p1_a_idx\"";
    assert_eq!(run(&mut indexing, "INSERT INTO p VALUES (1)"), Err(error.to_string()));
}

#[test]
fn a_row_outside_the_bounds_of_a_partitioned_target_is_not_routed() {
    let db = database(
        "CREATE TABLE p (a int) PARTITION BY LIST (a); \
         CREATE TABLE sub PARTITION OF p FOR VALUES IN (1, 2) PARTITION BY LIST (a); \
         CREATE TABLE leaf PARTITION OF sub DEFAULT",
    );
    let error = "new row for relation \"sub\" violates partition constraint";
    assert_eq!(run(&mut session(&db), "INSERT INTO sub VALUES (3)"), Err(error.to_string()));
}

const TWO_PARTITIONS: &str = "CREATE TABLE p (a int) PARTITION BY LIST (a); \
     CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2); \
     INSERT INTO p VALUES (1), (2)";
const DETACH: &str = "ALTER TABLE p DETACH PARTITION p1 CONCURRENTLY";
const READ: &str = "SELECT a::text FROM p ORDER BY 1";
const FINALIZE: &str = "ALTER TABLE p DETACH PARTITION p1 FINALIZE";

/// Leave the detach of `p1` pending: its second transaction runs into a timeout.
fn detach_until_timeout(db: &Arc<Database>) {
    let mut reader = session(db);
    run(&mut reader, "BEGIN; SELECT * FROM p").expect("reader");
    let mut detaching = session(db);
    run(&mut detaching, "SET statement_timeout = '300ms'").expect("timeout");
    assert_eq!(run(&mut detaching, DETACH), Err("canceling statement due to statement timeout".to_string()));
    run(&mut reader, "COMMIT").expect("commit");
}

#[test]
fn a_concurrent_detach_waits_for_readers_of_the_table_and_keeps_nobody_out() {
    let db = database(TWO_PARTITIONS);
    let (mut committed, mut repeatable, mut other) = (session(&db), session(&db), session(&db));
    run(&mut committed, "BEGIN; SELECT * FROM p").expect("read committed");
    run(&mut repeatable, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT * FROM p").expect("repeatable read");
    let detaching = start(&db, DETACH);
    until_blocked(&mut other);
    // Only the transaction that keeps its snapshot goes on with the partition.
    assert_eq!(run(&mut other, READ), texts(&["2"]));
    assert_eq!(run(&mut committed, READ), texts(&["2"]));
    assert_eq!(run(&mut repeatable, READ), texts(&["1", "2"]));
    run(&mut repeatable, "INSERT INTO p VALUES (1)").expect("insert under the old snapshot");
    let error = "no partition of relation \"p\" found for row";
    assert_eq!(run(&mut other, "INSERT INTO p VALUES (1)"), Err(error.to_string()));
    let pending = "SELECT inhdetachpending::text FROM pg_inherits WHERE inhrelid = 'p1'::regclass";
    assert_eq!(run(&mut other, pending), texts(&["true"]));
    run(&mut committed, "COMMIT").expect("commit");
    run(&mut repeatable, "COMMIT").expect("commit");
    assert_eq!(detaching.join().expect("thread"), texts(&[]));
    assert_eq!(run(&mut other, pending), texts(&[]));
    assert_eq!(run(&mut other, "SELECT a::text FROM p1"), texts(&["1", "1"]));
}

#[test]
fn a_cancelled_detach_stays_pending_until_it_is_finalized() {
    let db = database(TWO_PARTITIONS);
    detach_until_timeout(&db);
    let mut s = session(&db);
    assert_eq!(run(&mut s, READ), texts(&["2"]));
    let tree = "SELECT relid::text || ' ' || level FROM pg_partition_tree('p')";
    assert_eq!(run(&mut s, tree), texts(&["p 0", "p2 1"]));
    let errors = [
        ("ALTER TABLE p1 ALTER a SET NOT NULL", "cannot alter partition \"p1\" with an incomplete detach"),
        ("ALTER TABLE p1 OWNER TO CURRENT_USER", "cannot alter partition \"p1\" with an incomplete detach"),
        ("ALTER TABLE p DETACH PARTITION p1", "cannot detach partition \"p1\""),
        (
            "ALTER TABLE p DETACH PARTITION p2 CONCURRENTLY",
            "partition \"p1\" already pending detach in partitioned table \"public.p\"",
        ),
        ("ALTER TABLE p DETACH PARTITION p2 FINALIZE", "cannot complete detaching partition \"p2\""),
        ("CREATE TABLE n PARTITION OF p FOR VALUES IN (1)", "partition \"n\" would overlap partition \"p1\""),
        ("INSERT INTO p1 VALUES (3)", "new row for relation \"p1\" violates check constraint \"p1_a_check\""),
    ];
    for (sql, message) in errors {
        assert_eq!(run(&mut s, sql), Err(message.to_string()), "{sql}");
    }
    // A default partition does not take the rows of the one that is leaving.
    let into_default = "BEGIN; CREATE TABLE d PARTITION OF p DEFAULT; INSERT INTO p VALUES (1)";
    let error = "new row for relation \"d\" violates partition constraint";
    assert_eq!(run(&mut s, into_default), Err(error.to_string()));
    run(&mut s, "ROLLBACK").expect("rollback");
    assert_eq!(run(&mut s, &format!("BEGIN; {FINALIZE}; COMMIT")), texts(&[]));
    let left = "SELECT relispartition::text || ' ' || pg_get_constraintdef(c.oid) FROM pg_class r \
                JOIN pg_constraint c ON c.conrelid = r.oid WHERE relname = 'p1'";
    assert_eq!(run(&mut s, left), texts(&["false CHECK (((a IS NOT NULL) AND (a = 1)))"]));
}

#[test]
fn finalizing_needs_the_columns_the_table_got_meanwhile() {
    let db = database(TWO_PARTITIONS);
    detach_until_timeout(&db);
    let mut s = session(&db);
    run(&mut s, "ALTER TABLE p ADD c int").expect("add column");
    assert_eq!(run(&mut s, FINALIZE), Err("could not convert row type".to_string()));
    run(&mut s, "ALTER TABLE p DROP c").expect("drop column");
    assert_eq!(run(&mut s, FINALIZE), texts(&[]));
}

#[test]
fn foreign_keys_no_longer_find_rows_of_a_partition_that_is_leaving() {
    let db = database(
        "CREATE TABLE p (a int PRIMARY KEY) PARTITION BY LIST (a); \
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2); \
         INSERT INTO p VALUES (1), (2); CREATE TABLE r (a int REFERENCES p); INSERT INTO r VALUES (2)",
    );
    let mut reader = session(&db);
    // A row that refers to the partition keeps it.
    let error = "removing partition \"p2\" violates foreign key constraint \"r_a_fkey_2\"";
    let detach = "ALTER TABLE p DETACH PARTITION p2 CONCURRENTLY";
    assert_eq!(run(&mut reader, detach), Err(error.to_string()));
    // Once the detach is pending, even a transaction that still reads the partition cannot refer to it.
    run(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT * FROM p").expect("reader");
    let detaching = start(&db, DETACH);
    until_blocked(&mut session(&db));
    assert_eq!(run(&mut reader, "INSERT INTO r VALUES (2)"), texts(&[]));
    let error = "insert or update on table \"r\" violates foreign key constraint \"r_a_fkey\"";
    assert_eq!(run(&mut reader, "INSERT INTO r VALUES (1)"), Err(error.to_string()));
    run(&mut reader, "ROLLBACK").expect("rollback");
    assert_eq!(detaching.join().expect("thread"), texts(&[]));
}

#[test]
fn a_hash_partition_is_detached_concurrently_without_a_check() {
    let db = database(
        "CREATE TABLE p (a int) PARTITION BY HASH (a); \
         CREATE TABLE p1 PARTITION OF p FOR VALUES WITH (MODULUS 1, REMAINDER 0)",
    );
    let mut s = session(&db);
    assert_eq!(run(&mut s, DETACH), texts(&[]));
    assert_eq!(run(&mut s, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'p1'::regclass"), texts(&[]));
}

#[test]
fn a_detached_partition_gets_no_check_its_constraints_already_imply() {
    let db = database(
        "CREATE TABLE p (a int NOT NULL) PARTITION BY RANGE (a); \
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (MINVALUE) TO (MAXVALUE); \
         CREATE TABLE l (a int) PARTITION BY LIST (a); \
         CREATE TABLE l1 (a int, CONSTRAINT one CHECK (a = 1 AND a IS NOT NULL)); \
         ALTER TABLE l ATTACH PARTITION l1 FOR VALUES IN (1)",
    );
    let mut s = session(&db);
    run(&mut s, DETACH).expect("detach");
    run(&mut s, "ALTER TABLE l DETACH PARTITION l1 CONCURRENTLY").expect("detach");
    let checks = "SELECT conname::text FROM pg_constraint \
                  WHERE contype = 'c' AND conrelid IN ('p1'::regclass, 'l1'::regclass)";
    assert_eq!(run(&mut s, checks), texts(&["one"]));
}

#[test]
fn a_cached_plan_reads_the_partitions_there_are_now() {
    let db = database(TWO_PARTITIONS);
    let mut s = session(&db);
    run(&mut s, "SET plan_cache_mode = force_generic_plan; PREPARE q AS SELECT a::text FROM p ORDER BY a").expect("prepare");
    assert_eq!(run(&mut s, "EXECUTE q"), texts(&["1", "2"]));
    let mut other = session(&db);
    run(&mut other, "CREATE TABLE p3 PARTITION OF p FOR VALUES IN (3) PARTITION BY LIST (a)").expect("create");
    run(&mut other, "CREATE TABLE p3x PARTITION OF p3 DEFAULT; INSERT INTO p VALUES (3)").expect("create");
    assert_eq!(run(&mut s, "EXECUTE q"), texts(&["1", "2", "3"]));
    run(&mut other, DETACH).expect("detach");
    assert_eq!(run(&mut s, "EXECUTE q"), texts(&["2", "3"]));
    run(&mut other, "ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN (1)").expect("attach");
    assert_eq!(run(&mut s, "EXECUTE q"), texts(&["1", "2", "3"]));
}

#[test]
fn a_prepared_statement_holds_locks_on_its_tables_until_the_transaction_ends() {
    let db = database(TWO_PARTITIONS);
    let mut s = session(&db);
    run(&mut s, "BEGIN; PREPARE q AS INSERT INTO p SELECT a FROM p1").expect("prepare");
    let locks = "SELECT relation::regclass::text || ' ' || mode FROM pg_locks \
                 WHERE relation IN ('p'::regclass, 'p1'::regclass, 'p2'::regclass) ORDER BY 1";
    assert_eq!(run(&mut session(&db), locks), texts(&["p RowExclusiveLock", "p1 AccessShareLock"]));
    run(&mut s, "COMMIT").expect("commit");
    assert_eq!(run(&mut session(&db), locks), texts(&[]));
}

/// READ COMMITTED: a joined UPDATE and DELETE test the latest version of a row another transaction
/// changed, with the rows it was joined to (values from PostgreSQL 18.6).
#[test]
fn a_joined_update_and_delete_recheck_the_changed_row() {
    let db = database(
        "CREATE TABLE a (id int PRIMARY KEY, v int); CREATE TABLE j (id int, w int, unused text); \
         INSERT INTO a VALUES (1, 1), (2, 2), (3, 3); INSERT INTO j VALUES (1, 10, 'x'), (2, 20, 'y'), (3, 30, 'z')",
    );
    let mut writer = session(&db);
    run(&mut writer, "BEGIN; UPDATE a SET v = 100 WHERE id = 1; UPDATE a SET v = 200 WHERE id = 2; DELETE FROM a WHERE id = 3")
        .expect("writer");
    let update = start(&db, "UPDATE a SET v = v + j.w FROM j WHERE a.id = j.id AND a.v < 150 RETURNING a.id, a.v, j.w");
    until_blocked(&mut session(&db));
    run(&mut writer, "COMMIT").expect("commit");
    assert_eq!(update.join().expect("thread"), texts(&["Int4(1)|Int4(110)|Int4(10)"]));
    run(&mut writer, "BEGIN; UPDATE a SET v = v + 1").expect("writer");
    let delete = start(&db, "DELETE FROM a USING j WHERE a.id = j.id AND a.v < 150 RETURNING a.id, a.v, j.w");
    until_blocked(&mut session(&db));
    run(&mut writer, "COMMIT").expect("commit");
    assert_eq!(delete.join().expect("thread"), texts(&["Int4(1)|Int4(111)|Int4(10)"]));
}

/// PostgreSQL 18.6 updates the `pg_inherits` row to mark it, so it gets a new `xmin`.
#[test]
fn a_pending_detach_writes_the_inherits_row_anew() {
    let db = database(TWO_PARTITIONS);
    let row = "SELECT xmin::text FROM pg_inherits WHERE inhrelid = 'p1'::regclass";
    let mut s = session(&db);
    let before = run(&mut s, row).expect("row");
    detach_until_timeout(&db);
    assert_ne!(run(&mut s, row).expect("row"), before);
}

#[test]
fn finalize_and_a_newer_reader_of_the_partition_end_in_a_deadlock_error() {
    // PG `ATExecDetachPartitionFinalize` locks the partition and then waits for the older snapshots, so a
    // reader that goes on to the partition closes a cycle, which the deadlock detector breaks.
    let db = database(TWO_PARTITIONS);
    detach_until_timeout(&db);
    let mut reader = session(&db);
    run(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT * FROM p").expect("reader");
    let finalizing = start(&db, FINALIZE);
    until_blocked(&mut session(&db));
    let read = run(&mut reader, "SELECT a::text FROM p1");
    run(&mut reader, "ROLLBACK").expect("rollback");
    let finalized = finalizing.join().expect("thread");
    let failed: Vec<String> = [read.err(), finalized.err()].into_iter().flatten().collect();
    assert_eq!(failed, vec!["deadlock detected".to_string()]);
}
