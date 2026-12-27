//! An index that an open cursor reads is not rebuilt, and a sequence it reads is not dropped (PostgreSQL
//! `CheckTableNotInUse`). Answers are PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn reindex_and_drop_sequence_wait_for_the_cursor() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for statement in ["CREATE TABLE t (a int PRIMARY KEY)", "INSERT INTO t VALUES (1), (2)", "CREATE SEQUENCE sq"] {
        execute(&mut s, statement);
    }
    let refused = |what: &str| format!("55006 cannot {what} because it is being used by active queries in this session");
    let cases = [
        ("SELECT * FROM t WHERE a = 1", "REINDEX INDEX t_pkey", Some("REINDEX INDEX \"t_pkey\"")),
        ("SELECT * FROM t WHERE a = 1", "REINDEX TABLE t", Some("REINDEX INDEX \"t_pkey\"")),
        ("SELECT * FROM sq", "DROP SEQUENCE sq", Some("DROP TABLE \"sq\"")),
        // A scan that does not use the index leaves it closed.
        ("SELECT * FROM t", "REINDEX TABLE t", None),
    ];
    for (query, command, refusal) in cases {
        execute(&mut s, "BEGIN");
        execute(&mut s, &format!("DECLARE c CURSOR FOR {query}"));
        execute(&mut s, "FETCH c");
        assert_eq!(seen(&mut s, command), refusal.map(refused).unwrap_or_default(), "{command} beside {query}");
        execute(&mut s, "ROLLBACK");
    }
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT * FROM sq");
    execute(&mut s, "CLOSE c");
    execute(&mut s, "DROP SEQUENCE sq");
    execute(&mut s, "COMMIT");
}
