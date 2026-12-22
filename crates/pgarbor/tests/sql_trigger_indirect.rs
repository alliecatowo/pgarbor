//! BEFORE ROW triggers on indirect writes: upsert, foreign-key actions, partition routing and
//! tables with stored generated columns.

mod support;

use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn count(s: &mut Session, filter: &str) -> usize {
    rows(s, &format!("SELECT 1 FROM {filter}")).len()
}

#[test]
fn triggers_fire_on_upsert_cascade_and_routed_rows_before_generated_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (id int4 PRIMARY KEY)",
        "CREATE TABLE c (id int4 PRIMARY KEY, pid int4 REFERENCES p ON UPDATE CASCADE, n int4, \
         g int4 GENERATED ALWAYS AS (n * 2) STORED)",
        "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN \
         new.n = coalesce(new.n, 0) + 1; RETURN new; END $$",
        "CREATE TRIGGER t BEFORE INSERT OR UPDATE ON c FOR EACH ROW EXECUTE FUNCTION bump()",
        "INSERT INTO p VALUES (1)",
        "INSERT INTO c VALUES (1, 1, 0)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(count(&mut s, "c WHERE n = 1 AND g = 2"), 1);
    execute(&mut s, "INSERT INTO c VALUES (1, 1, 10) ON CONFLICT (id) DO UPDATE SET n = excluded.n");
    // BEFORE INSERT bumps the proposed row, BEFORE UPDATE the stored one.
    assert_eq!(count(&mut s, "c WHERE n = 12 AND g = 24"), 1);
    execute(&mut s, "UPDATE p SET id = 2");
    assert_eq!(count(&mut s, "c WHERE pid = 2 AND n = 13 AND g = 26"), 1);

    for sql in [
        "CREATE TABLE r (k int4, n int4) PARTITION BY LIST (k)",
        "CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1)",
        "CREATE TRIGGER t BEFORE INSERT ON r1 FOR EACH ROW EXECUTE FUNCTION bump()",
        "INSERT INTO r VALUES (1, 4)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(count(&mut s, "r WHERE n = 5"), 1);
}
