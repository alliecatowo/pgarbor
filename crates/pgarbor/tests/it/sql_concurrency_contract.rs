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
            b.simple_query("MERGE INTO t USING s ON t.k=s.k WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(2,s.k)").map(drop).map_err(|e| e.message)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waited = !merge.is_finished();
        a.simple_query("COMMIT").expect("commit");
        assert_eq!(merge.join().expect("merge thread"), Ok(()));
        assert!(waited, "did not wait");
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
            let sql="MERGE INTO t USING s ON t.k=s.k WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(2,s.k) \
                     RETURNING concat_ws(',',merge_action(),t.id,old.ctid IS NULL,new.ctid=t.ctid,t.xmin IS NOT NULL,new.tableoid::regclass)";
            b.simple_query(sql).map(|mut output| output.remove(0).result).map_err(|e| e.message)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waited = !merge.is_finished();
        a.simple_query("COMMIT").expect("commit");
        let got = merge.join().expect("merge thread");
        assert!(waited, "did not wait");
        got
    });
    match got {
        Ok(StatementResult::Rows {rows,..}) => assert_eq!(rows, [[Datum::text("INSERT,2,t,t,t,t")]]),
        other => panic!("wrong result: {other:?}"),
    }
}
