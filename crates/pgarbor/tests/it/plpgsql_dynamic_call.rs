//! A CALL or DO that `EXECUTE` runs is atomic: it cannot end the transaction, whatever the routine around it may
//! do. Expected results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn execute_call_cannot_end_the_transaction() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE z(a int);
         CREATE PROCEDURE pr() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO z VALUES (1); COMMIT; END $$;
         CREATE PROCEDURE rb() LANGUAGE plpgsql AS $$ BEGIN ROLLBACK; END $$;
         CREATE PROCEDURE nest() LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'call pr()'; END $$;",
    );
    for sql in [
        "DO $$ BEGIN EXECUTE 'call pr()'; END $$",
        "DO $$ BEGIN EXECUTE 'call rb()'; END $$",
        "DO $$ BEGIN EXECUTE 'do $x$ begin commit; end $x$'; END $$",
        "CALL nest()",
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("2D000", "invalid transaction termination"), "{sql}");
    }
    assert_eq!(seen(&mut s, "SELECT count(*) FROM z"), "0");
    // Written in the routine, both may.
    execute(&mut s, "DO $$ BEGIN CALL pr(); DO 'begin commit; end'; END $$");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM z"), "1");
}
