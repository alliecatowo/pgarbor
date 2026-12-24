//! A view over a view whose INSTEAD OF triggers carry out the changes: the upper view's condition restricts the
//! rows that UPDATE, DELETE and MERGE reach. A security barrier view's condition is applied too, and runs before a
//! leaky function (PostgreSQL 18.7 drops that one; see contracts/amendments).

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup(s: &mut Session) {
    for sql in [
        "CREATE TABLE bt(a int PRIMARY KEY)",
        "INSERT INTO bt VALUES (1), (4), (16)",
        "CREATE TABLE allow(x int)",
        "INSERT INTO allow VALUES (1), (4)",
        "CREATE TABLE seen(a int)",
        "CREATE VIEW v1 AS SELECT * FROM bt",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO seen VALUES (old.a); \
         IF tg_op = 'DELETE' THEN RETURN old; END IF; RETURN new; END $$",
        "CREATE TRIGGER ti INSTEAD OF INSERT OR UPDATE OR DELETE ON v1 FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE FUNCTION leak(int) RETURNS bool LANGUAGE plpgsql COST 0.0000001 AS \
         $$ BEGIN IF $1 > 10 THEN RAISE EXCEPTION 'leaked'; END IF; RETURN true; END $$",
        "CREATE VIEW plain AS SELECT * FROM v1 WHERE a < 10",
        "CREATE VIEW barrier WITH (security_barrier) AS SELECT * FROM v1 WHERE a < 10",
        "CREATE VIEW listed WITH (security_barrier) AS SELECT * FROM v1 WHERE a IN (SELECT x FROM allow)",
    ] {
        execute(s, sql);
    }
}

#[test]
fn changes_reach_only_the_rows_of_the_view() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    setup(&mut s);
    for view in ["plain", "barrier", "listed"] {
        for sql in [
            format!("UPDATE {view} SET a = a WHERE leak(a)"),
            format!("DELETE FROM {view} WHERE leak(a)"),
            format!("MERGE INTO {view} t USING (SELECT 16) s(a) ON t.a = s.a AND leak(t.a) WHEN NOT MATCHED BY SOURCE THEN DELETE"),
            format!("MERGE INTO {view} t USING (VALUES (1), (16)) s(a) ON t.a = s.a AND leak(t.a) WHEN MATCHED THEN DELETE"),
        ] {
            execute(&mut s, "DELETE FROM seen");
            execute(&mut s, &sql);
            let outside = rows(&mut s, "SELECT count(*) FROM seen WHERE a > 10");
            assert_eq!(outside, [[Datum::Int8(0)]], "{sql}");
            assert_ne!(rows(&mut s, "SELECT count(*) FROM seen"), [[Datum::Int8(0)]], "{sql}");
        }
    }
}

#[test]
fn a_leaky_condition_of_an_upper_view_runs_after_the_views_below() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    setup(&mut s);
    for sql in [
        "CREATE FUNCTION small(int) RETURNS bool LANGUAGE plpgsql STABLE COST 10000 AS $$ BEGIN RETURN $1 < 10; END $$",
        "CREATE VIEW costly WITH (security_barrier) AS SELECT * FROM v1 WHERE small(a)",
        "CREATE VIEW over_listed WITH (security_barrier) AS SELECT * FROM listed WHERE leak(a)",
        "CREATE VIEW over_costly WITH (security_barrier) AS SELECT * FROM costly WHERE leak(a)",
        "CREATE VIEW plain_over_listed AS SELECT * FROM listed WHERE leak(a)",
    ] {
        execute(&mut s, sql);
    }
    for view in ["over_listed", "over_costly", "plain_over_listed"] {
        execute(&mut s, &format!("DELETE FROM {view}"));
        execute(&mut s, &format!("MERGE INTO {view} t USING bt s ON t.a = s.a WHEN MATCHED THEN DELETE"));
    }
}
