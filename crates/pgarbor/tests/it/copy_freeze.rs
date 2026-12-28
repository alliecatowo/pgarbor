//! COPY FROM ... (FREEZE) needs storage made by the current subtransaction. Outcomes are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, MemChannel, Session};
use support::{execute, session};

const NOT_NEW: &str =
    "cannot perform COPY FREEZE because the table was not created or truncated in the current subtransaction";
const ACTIVITY: &str = "cannot perform COPY FREEZE because of prior transaction activity";

fn freeze(s: &mut Session, table: &str) -> Result<String, String> {
    s.set_copy_channel(Some(Box::new(MemChannel { input: Some(b"1\n".to_vec()), output: Vec::new() })));
    match s.simple_query(&format!("COPY {table} FROM STDIN (FREEZE)")) {
        Ok(out) => Ok(out[0].result.tag().to_string()),
        Err(e) => Err(e.message.clone()),
    }
}

#[test]
fn freeze_follows_the_subtransaction_that_made_the_storage() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE f (a int)");
    execute(&mut s, "CREATE TABLE p (a int) PARTITION BY RANGE (a)");
    let not_new = || Err(NOT_NEW.to_string());
    for (before, table, want) in [
        (vec![], "f", not_new()),
        (vec!["TRUNCATE f"], "f", Ok("COPY 1".to_string())),
        (vec!["TRUNCATE f", "SAVEPOINT s"], "f", not_new()),
        (vec!["SAVEPOINT s", "TRUNCATE f", "RELEASE s"], "f", Ok("COPY 1".to_string())),
        (vec!["TRUNCATE f", "SAVEPOINT s", "TRUNCATE f", "ROLLBACK TO s", "RELEASE s"], "f", not_new()),
        (
            vec!["CREATE TABLE g (a int)", "SAVEPOINT s", "TRUNCATE g", "ROLLBACK TO s", "RELEASE s"],
            "g",
            Ok("COPY 1".to_string()),
        ),
        (vec!["ALTER TABLE f ALTER a TYPE int8"], "f", Ok("COPY 1".to_string())),
        (vec!["TRUNCATE f", "DECLARE c CURSOR FOR SELECT 1"], "f", Err(ACTIVITY.to_string())),
        (vec!["TRUNCATE p"], "p", Err("cannot perform COPY FREEZE on a partitioned table".to_string())),
    ] {
        execute(&mut s, "BEGIN");
        before.iter().for_each(|sql| execute(&mut s, sql));
        assert_eq!(freeze(&mut s, table), want, "after {before:?}");
        execute(&mut s, "ROLLBACK");
    }
}
