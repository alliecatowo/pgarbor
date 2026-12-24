use pgarbor::{Database, Datum, Session, SessionOptions, StatementResult};

fn value(s: &mut Session) -> i32 {
    let output=s.simple_query("SELECT value FROM t WHERE id=1").expect("read");
    match &output[0].result {
        StatementResult::Rows {rows,..} if rows.len()==1 => match rows[0][0] {Datum::Int4(v)=>v,_=>panic!("wrong type")},
        other=>panic!("wrong rows: {other:?}"),
    }
}
#[test]
fn read_committed_refreshes_between_statements() {
    let db=Database::in_memory().expect("database");
    let mut a=db.session("main",SessionOptions::default()).expect("session a");
    let mut b=db.session("main",SessionOptions::default()).expect("session b");
    a.simple_query("CREATE TABLE t(id int primary key,value int); INSERT INTO t VALUES(1,10)").expect("setup");
    a.simple_query("BEGIN ISOLATION LEVEL READ COMMITTED").expect("begin");
    assert_eq!(value(&mut a),10);
    b.simple_query("UPDATE t SET value=20 WHERE id=1").expect("concurrent commit");
    assert_eq!(value(&mut a),20);
    a.simple_query("ROLLBACK").expect("rollback");
}
#[test]
fn repeatable_read_retains_first_statement_snapshot() {
    let db=Database::in_memory().expect("database");
    let mut a=db.session("main",SessionOptions::default()).expect("session a");
    let mut b=db.session("main",SessionOptions::default()).expect("session b");
    a.simple_query("CREATE TABLE t(id int primary key,value int); INSERT INTO t VALUES(1,10)").expect("setup");
    a.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ").expect("begin");
    assert_eq!(value(&mut a),10);
    b.simple_query("UPDATE t SET value=20 WHERE id=1").expect("concurrent commit");
    assert_eq!(value(&mut a),10);
    a.simple_query("ROLLBACK").expect("rollback");
    assert_eq!(value(&mut a),20);
}
#[test]
fn failed_multirow_unique_statement_leaves_no_partial_rows() {
    let db=Database::in_memory().expect("database");
    let mut s=db.session("main",SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int primary key,value int)").expect("setup");
    assert_eq!(s.simple_query("INSERT INTO t VALUES(1,10),(1,20)").unwrap_err().sqlstate.code(),"23505");
    let output=s.simple_query("SELECT id FROM t").expect("recover");
    assert!(matches!(&output[0].result,StatementResult::Rows {rows,..} if rows.is_empty()));
}

/// PostgreSQL 18.6: a target row that a concurrent update moved off the join is NOT MATCHED BY
/// SOURCE, and then the source row is NOT MATCHED BY TARGET.
#[test]
fn merge_handles_a_target_row_that_stops_joining() {
    let update = "WHEN MATCHED THEN UPDATE SET v='upd'";
    let insert = "WHEN NOT MATCHED THEN INSERT VALUES(2,s.k,'ins')";
    let by_source = "WHEN NOT MATCHED BY SOURCE AND t.k=9 THEN UPDATE SET v='bysrc'";
    let cases: [(String, &[&str]); 3] = [
        (format!("{update} {insert}"), &["INSERT,2,1,ins"]),
        (format!("{update} {insert} {by_source}"), &["UPDATE,1,9,bysrc", "INSERT,2,1,ins"]),
        (format!("{update} {by_source}"), &["UPDATE,1,9,bysrc"]),
    ];
    for (clauses, expected) in cases {
        let db=Database::in_memory().expect("database");
        let mut a=db.session("main",SessionOptions::default()).expect("session a");
        a.simple_query("CREATE TABLE t(id int,k int,v text); CREATE TABLE s(k int); INSERT INTO t VALUES(1,1,'a'); INSERT INTO s VALUES(1)").expect("setup");
        a.simple_query("BEGIN; UPDATE t SET k=9 WHERE id=1").expect("concurrent update");
        let got = std::thread::scope(|scope| {
            let merge = scope.spawn(|| {
                let mut b=db.session("main",SessionOptions::default()).expect("session b");
                let sql=format!("MERGE INTO t USING s ON t.k=s.k {clauses} RETURNING concat_ws(',',merge_action(),t.id,t.k,t.v)");
                let output=b.simple_query(&sql).expect("merge");
                match &output[0].result {
                    StatementResult::Rows {rows,..} => rows.iter().map(|r| match &r[0] {Datum::Text(v)=>v.clone(),_=>panic!("wrong type")}).collect::<Vec<_>>(),
                    other=>panic!("wrong result: {other:?}"),
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!merge.is_finished(), "{clauses}: did not wait");
            a.simple_query("COMMIT").expect("commit");
            merge.join().expect("merge thread")
        });
        assert_eq!(got, expected, "{clauses}");
    }
}

fn text(s: &mut Session, sql: &str) -> String {
    match &s.simple_query(sql).expect(sql)[0].result {
        StatementResult::Rows { rows, .. } => match &rows[0][0] { Datum::Text(v) => v.clone(), other => panic!("{sql}: {other:?}") },
        other => panic!("{sql}: {other:?}"),
    }
}

/// PostgreSQL 18.6: a statement that locks a table works on the rows committed while it waited for the
/// lock, although it began before them.
#[test]
fn ddl_sees_the_rows_committed_while_it_waited() {
    for (ddl, left) in [
        ("TRUNCATE t", "0 -"),
        ("CREATE INDEX ix ON t(b)", "2 2"),
        ("ALTER TABLE t ALTER a TYPE bigint", "2 2"),
        ("ALTER TABLE t ADD c float8 DEFAULT random()", "2 2"),
        ("VACUUM FULL t", "2 2"),
        ("CLUSTER t USING t_pkey", "2 2"),
        ("REINDEX TABLE t", "2 2"),
    ] {
        for isolation in ["read committed", "repeatable read"] {
            let db = Database::in_memory().expect("database");
            let mut writer = db.session("main", SessionOptions::default()).expect("writer");
            writer.simple_query("CREATE TABLE t(a int PRIMARY KEY, b text); INSERT INTO t VALUES (1, 'x')").expect("setup");
            writer.simple_query("BEGIN; INSERT INTO t VALUES (2, 'y')").expect("insert");
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| {
                    let mut s = db.session("main", SessionOptions::default()).expect("session");
                    s.simple_query(&format!("SET default_transaction_isolation = '{isolation}'")).expect("isolation");
                    s.simple_query(ddl).map(|_| ())
                });
                // Wait until the statement blocks on the writer's lock. A statement rejected before it locks
                // finishes instead, and the deadline keeps a stuck run from spinning forever.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while !waiting.is_finished()
                    && std::time::Instant::now() < deadline
                    && text(&mut writer, "SELECT count(*)::text FROM pg_locks WHERE NOT granted") == "0"
                {
                    std::thread::yield_now();
                }
                // Whether the statement waited is seen before the writer releases its lock.
                let waited = text(&mut writer, "SELECT count(*)::text FROM pg_locks WHERE NOT granted") != "0";
                // Release the writer before joining, so that a failed wait cannot block the join.
                let committed = writer.simple_query("COMMIT").map(drop);
                let result = waiting.join().expect("thread");
                committed.expect("commit");
                result.unwrap_or_else(|e| panic!("{ddl} ({isolation}): {e:?}"));
                assert!(waited, "{ddl} ({isolation}): the statement did not wait for the writer");
            });
            let rows = "SELECT count(*) || ' ' || coalesce(max(a)::text, '-') FROM t WHERE a > 0";
            assert_eq!(text(&mut writer, rows), left, "{ddl} ({isolation})");
            writer.simple_query("SET enable_seqscan = off").expect("setting");
            assert_eq!(text(&mut writer, rows), left, "{ddl} ({isolation}), by index");
            if ddl.starts_with("CREATE INDEX") {
                // The index on b must hold the row committed during the wait, so look up that row through it.
                let plan = match &writer.simple_query("EXPLAIN (COSTS OFF) SELECT a FROM t WHERE b = 'y'").expect("plan")[0].result {
                    StatementResult::Rows { rows, .. } => format!("{rows:?}"),
                    other => panic!("{other:?}"),
                };
                assert!(plan.contains("Bitmap Index Scan on ix"), "{ddl} ({isolation}): {plan}");
                assert_eq!(text(&mut writer, "SELECT count(*)::text FROM t WHERE b = 'y'"), "1", "{ddl} ({isolation})");
            }
        }
    }
}

/// A portal bound before another session's DDL runs against the new catalog, like a statement of the
/// simple protocol.
#[test]
fn a_bound_query_survives_ddl_of_another_session() {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let mut b = db.session("main", SessionOptions::default()).expect("session b");
    a.simple_query("CREATE TABLE t(a int, b int); INSERT INTO t VALUES (1, 10), (2, 20); CREATE INDEX ix ON t(b)").expect("setup");
    // As in PostgreSQL, the bound query locks `t` until the Sync, so the DDL of another session waits for it.
    for ddl in ["DROP INDEX ix", "ALTER TABLE t ADD c int DEFAULT 7", "ALTER TABLE t DROP c", "ALTER TABLE t ALTER b TYPE bigint", "VACUUM FULL t"] {
        a.parse("", "SELECT a FROM t WHERE b = 20", &[]).expect("parse");
        a.bind("", "", &[], &[], &[]).expect("bind");
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                let mut b = db.session("main", SessionOptions::default()).expect("session b");
                b.simple_query("SET lock_timeout = '20s'").expect("lock_timeout");
                b.simple_query(ddl).map(drop).map_err(|e| e.message)
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            let waited = !other.is_finished();
            // The Sync releases the portal's locks before anything can fail, so the DDL thread is never left waiting.
            let out = a.execute("", 0);
            let synced = a.sync();
            let out = out.unwrap_or_else(|e| panic!("{ddl}: {e:?}"));
            assert_eq!(out.rows, vec![vec![Some(b"2".to_vec())]], "{ddl}");
            synced.expect("sync");
            assert_eq!(other.join().expect("ddl thread"), Ok(()), "{ddl}");
            assert!(waited, "{ddl} did not wait");
        });
    }
    a.parse("s", "SELECT b FROM t", &[]).expect("parse");
    a.sync().expect("sync");
    b.simple_query("ALTER TABLE t ALTER b TYPE text").expect("ddl");
    let error = a.bind("", "s", &[], &[], &[]).and_then(|_| a.execute("", 0).map(drop)).expect_err("another row type");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("0A000", "cached plan must not change result type"));
}

/// PostgreSQL 18.6: that inserted row is in the transition table too.
#[test]
fn merge_puts_in_the_transition_table_the_row_inserted_after_the_target_stops_joining() {
    let db=Database::in_memory().expect("database");
    let mut a=db.session("main",SessionOptions::default()).expect("session a");
    a.simple_query("CREATE TABLE t(id int,k int); CREATE TABLE s(k int); CREATE TABLE log(id int); INSERT INTO t VALUES(1,1); INSERT INTO s VALUES(1); \
                    CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN INSERT INTO log SELECT id FROM added; RETURN NULL; END'; \
                    CREATE TRIGGER note AFTER INSERT ON t REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION note()").expect("setup");
    a.simple_query("BEGIN; UPDATE t SET k=9 WHERE id=1").expect("concurrent update");
    std::thread::scope(|scope| {
        let merge = scope.spawn(|| {
            let mut b=db.session("main",SessionOptions::default()).expect("session b");
            b.simple_query("SET lock_timeout = '20s'").expect("lock_timeout");
            b.simple_query("MERGE INTO t USING s ON t.k=s.k WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(2,s.k)").map(drop).map_err(|e| e.message)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waited = !merge.is_finished();
        let committed = a.simple_query("COMMIT").map(drop).map_err(|e| e.message);
        let merged = merge.join().expect("merge thread");
        assert!(waited, "did not wait");
        committed.expect("commit");
        assert_eq!(merged, Ok(()));
    });
    let output=a.simple_query("SELECT id FROM log").expect("log");
    assert!(matches!(&output[0].result,StatementResult::Rows {rows,..} if rows == &[[Datum::Int4(2)]]), "{:?}", output[0].result);
}

/// PostgreSQL 18.6: the row inserted for a source row whose target stopped joining has system columns
/// in RETURNING like any other inserted row.
#[test]
fn merge_returns_system_columns_of_the_row_inserted_after_the_target_stops_joining() {
    let db=Database::in_memory().expect("database");
    let mut a=db.session("main",SessionOptions::default()).expect("session a");
    a.simple_query("CREATE TABLE t(id int,k int); CREATE TABLE s(k int); INSERT INTO t VALUES(1,1); INSERT INTO s VALUES(1)").expect("setup");
    a.simple_query("BEGIN; UPDATE t SET k=9 WHERE id=1").expect("concurrent update");
    let got = std::thread::scope(|scope| {
        let merge = scope.spawn(|| {
            let mut b=db.session("main",SessionOptions::default()).expect("session b");
            b.simple_query("SET lock_timeout = '20s'").expect("lock_timeout");
            let sql="MERGE INTO t USING s ON t.k=s.k WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(2,s.k) \
                     RETURNING concat_ws(',',merge_action(),t.id,old.ctid IS NULL,new.ctid=t.ctid,t.xmin IS NOT NULL,new.tableoid::regclass)";
            b.simple_query(sql).map(|mut output| output.remove(0).result).map_err(|e| e.message)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waited = !merge.is_finished();
        let committed = a.simple_query("COMMIT").map(drop).map_err(|e| e.message);
        let got = merge.join().expect("merge thread");
        assert!(waited, "did not wait");
        committed.expect("commit");
        got
    });
    match got {
        Ok(StatementResult::Rows {rows,..}) => assert_eq!(rows, [[Datum::text("INSERT,2,t,t,t,t")]]),
        other => panic!("wrong result: {other:?}"),
    }
}

/// A DDL that waits behind a lock gives up at its lock_timeout, so a test that holds the lock too long fails with
/// PostgreSQL's error instead of waiting forever.
#[test]
fn a_ddl_waiting_behind_a_lock_gives_up_at_its_lock_timeout() {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let mut b = db.session("main", SessionOptions::default()).expect("session b");
    a.simple_query("CREATE TABLE t(a int)").expect("setup");
    a.simple_query("BEGIN; LOCK TABLE t IN ACCESS SHARE MODE").expect("lock");
    b.simple_query("SET lock_timeout = '50ms'").expect("lock_timeout");
    let error = b.simple_query("ALTER TABLE t ADD c int").expect_err("lock timeout");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("55P03", "canceling statement due to lock timeout"));
    a.simple_query("COMMIT").expect("commit");
}
