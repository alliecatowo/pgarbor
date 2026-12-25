//! `INSERT ... ON CONFLICT` inserts speculatively: another inserter of the key waits on its token.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{execute, rows, session};

fn until(s: &mut pgarbor::Session, sql: &str) {
    let start = Instant::now();
    while rows(s, sql) != vec![vec![Datum::Int8(1)]] {
        assert!(start.elapsed() < Duration::from_secs(20), "never true: {sql}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_second_inserter_waits_on_the_speculative_token() {
    let db = Arc::new(Database::in_memory().expect("database"));
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(k text PRIMARY KEY, v text)");
    execute(
        &mut a,
        "CREATE FUNCTION gate(text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN \
         IF current_setting('application_name') = 'first' THEN PERFORM pg_advisory_xact_lock(1); END IF; \
         RETURN $1; END $$",
    );
    // Created after the arbiter: it is evaluated while the arbiter's entry is already there.
    execute(&mut a, "CREATE INDEX t_gate ON t (gate(k))");
    execute(&mut a, "SELECT pg_advisory_lock(1)");
    let insert = |name: &'static str| {
        let db = db.clone();
        std::thread::spawn(move || {
            let mut s = session(&db, "main");
            execute(&mut s, &format!("SET application_name = '{name}'"));
            let sql = format!("INSERT INTO t VALUES ('k', '{name}') ON CONFLICT (k) DO UPDATE SET v = t.v || ', {name}'");
            execute(&mut s, &sql);
        })
    };
    let first = insert("first");
    until(&mut a, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted");
    let second = insert("second");
    until(
        &mut a,
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity s USING (pid) WHERE l.locktype = 'spectoken' \
         AND s.application_name = 'second' AND l.mode = 'ShareLock' AND NOT l.granted \
         AND l.database IS NULL AND l.transactionid IS NOT NULL AND l.objid IS NOT NULL",
    );
    execute(&mut a, "SELECT pg_advisory_unlock(1)");
    first.join().expect("first");
    second.join().expect("second");
    assert_eq!(rows(&mut a, "SELECT v FROM t"), vec![vec![Datum::Text("first, second".into())]]);
}
