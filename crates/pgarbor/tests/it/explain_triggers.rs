//! The trigger lines of `EXPLAIN ANALYZE`. Every expected line is recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const SETUP: &str = "
    CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN coalesce(new, old); END $$;
    CREATE TABLE pk(id int PRIMARY KEY, x int);
    CREATE TABLE fk1(id int REFERENCES pk ON DELETE CASCADE ON UPDATE CASCADE, y int);
    CREATE TABLE fk2(id int REFERENCES pk DEFERRABLE INITIALLY DEFERRED);
    INSERT INTO pk VALUES (1, 1), (2, 2), (3, 3), (4, 4);
    INSERT INTO fk1 VALUES (1, 1), (1, 2), (2, 2);
    CREATE TRIGGER b_row BEFORE INSERT OR UPDATE OR DELETE ON pk FOR EACH ROW EXECUTE FUNCTION tf();
    CREATE TRIGGER a_row AFTER INSERT OR UPDATE OR DELETE ON pk FOR EACH ROW EXECUTE FUNCTION tf();
    CREATE TRIGGER s_after AFTER INSERT OR UPDATE OR DELETE ON pk FOR EACH STATEMENT EXECUTE FUNCTION tf();
    CREATE TRIGGER s_before BEFORE INSERT OR UPDATE OR DELETE ON pk FOR EACH STATEMENT EXECUTE FUNCTION tf();
    CREATE CONSTRAINT TRIGGER ct AFTER INSERT ON pk DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION tf();
    CREATE CONSTRAINT TRIGGER ctd AFTER INSERT ON pk DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION tf();
    CREATE TRIGGER w_row BEFORE UPDATE ON pk FOR EACH ROW WHEN (old.x <> new.x) EXECUTE FUNCTION tf();
    CREATE TABLE par(id int REFERENCES pk, k int) PARTITION BY LIST (k);
    CREATE TABLE par1 PARTITION OF par FOR VALUES IN (1);
    CREATE TABLE par2 PARTITION OF par FOR VALUES IN (2);
    CREATE TRIGGER pt AFTER INSERT ON par FOR EACH ROW EXECUTE FUNCTION tf();
    CREATE TABLE du(a int UNIQUE DEFERRABLE INITIALLY IMMEDIATE);
";

fn trigger_lines(s: &mut Session, options: &str, sql: &str) -> Vec<String> {
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    let explain = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF{options}) {sql}");
    rows(s, &explain).into_iter().map(text).filter(|l| l.contains("Trigger")).collect()
}

#[test]
fn every_trigger_a_statement_calls_is_listed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    let statements: [(&str, &[&str]); 14] = [
        (
            "INSERT INTO pk VALUES (10, 1), (11, 2)",
            &[
                "Trigger a_row: calls=2",
                "Trigger b_row: calls=2",
                "Trigger for constraint ct: calls=2",
                "Trigger s_after: calls=1",
                "Trigger s_before: calls=1",
            ],
        ),
        (
            "UPDATE pk SET x = 5, id = id WHERE id < 3",
            &[
                "Trigger a_row: calls=2",
                "Trigger b_row: calls=2",
                "Trigger s_after: calls=1",
                "Trigger s_before: calls=1",
                "Trigger w_row: calls=2",
            ],
        ),
        // The action changes `fk1`, whose check then runs for this statement.
        (
            "UPDATE pk SET id = 20 WHERE id = 1",
            &[
                "Trigger for constraint fk1_id_fkey on pk: calls=1",
                "Trigger for constraint par_id_fkey on pk: calls=1",
                "Trigger a_row on pk: calls=1",
                "Trigger b_row on pk: calls=1",
                "Trigger s_after on pk: calls=1",
                "Trigger s_before on pk: calls=1",
                "Trigger for constraint fk1_id_fkey on fk1: calls=2",
            ],
        ),
        (
            "DELETE FROM pk WHERE id = 2",
            &[
                "Trigger for constraint fk1_id_fkey: calls=1",
                "Trigger for constraint par_id_fkey: calls=1",
                "Trigger a_row: calls=1",
                "Trigger b_row: calls=1",
                "Trigger s_after: calls=1",
                "Trigger s_before: calls=1",
            ],
        ),
        ("DELETE FROM pk WHERE id = 200", &["Trigger s_after: calls=1", "Trigger s_before: calls=1"]),
        ("INSERT INTO fk1 VALUES (NULL, 1), (3, 3)", &["Trigger for constraint fk1_id_fkey: calls=2"]),
        ("UPDATE fk1 SET y = 5", &[]),
        ("UPDATE fk1 SET id = NULL", &[]),
        ("UPDATE fk1 SET id = 3", &["Trigger for constraint fk1_id_fkey: calls=4"]),
        // Deferred to the end of the transaction.
        ("INSERT INTO fk2 VALUES (3)", &[]),
        (
            "INSERT INTO par VALUES (3, 1), (3, 2), (3, 2)",
            &[
                "Trigger for constraint par_id_fkey on par1: calls=1",
                "Trigger pt on par1: calls=1",
                "Trigger for constraint par_id_fkey on par2: calls=2",
                "Trigger pt on par2: calls=2",
            ],
        ),
        (
            "UPDATE par SET k = 1 WHERE k = 2",
            &["Trigger for constraint par_id_fkey on par1: calls=2", "Trigger pt on par1: calls=2"],
        ),
        (
            "WITH x AS (INSERT INTO pk VALUES (50, 1) RETURNING id) INSERT INTO fk1 SELECT id FROM x",
            &[
                "Trigger a_row on pk: calls=1",
                "Trigger b_row on pk: calls=1",
                "Trigger for constraint ct on pk: calls=1",
                "Trigger s_after on pk: calls=1",
                "Trigger s_before on pk: calls=1",
                "Trigger for constraint fk1_id_fkey on fk1: calls=1",
            ],
        ),
        ("INSERT INTO du VALUES (1), (2)", &[]),
    ];
    for (sql, expected) in statements {
        assert_eq!(trigger_lines(&mut s, "", sql), *expected, "{sql}");
    }
    assert_eq!(trigger_lines(&mut s, "", "UPDATE du SET a = a + 1"), ["Trigger for constraint du_a_key: calls=1"]);
}

#[test]
fn the_name_of_a_constraint_trigger_shows_with_verbose_and_in_other_formats() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    let line = trigger_lines(&mut s, ", VERBOSE", "INSERT INTO fk1 VALUES (3, 3)").concat();
    assert!(line.starts_with("Trigger RI_ConstraintTrigger_c_"), "{line}");
    assert!(line.ends_with(" for constraint fk1_id_fkey: calls=1"), "{line}");
    let explain = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF, FORMAT YAML) INSERT INTO pk VALUES (30, 3)";
    let document = rows(&mut s, explain);
    let Some(Datum::Text(document)) = document.first().and_then(|r| r.first()) else { panic!("{document:?}") };
    let ct = "    - Trigger Name: \"ct\"\n      Constraint Name: \"ct\"\n      Relation: \"pk\"\n      Calls: 1\n";
    assert!(document.contains("  Triggers: \n    - Trigger Name: \"a_row\"\n      Relation: \"pk\"\n      Calls: 1\n"), "{document}");
    assert!(document.contains(ct), "{document}");
}

/// PostgreSQL queues the check of an inserted row whatever its key is.
#[test]
fn an_inserted_null_key_leaves_a_pending_deferred_check() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    s.simple_query("BEGIN; INSERT INTO fk2 VALUES (NULL)").expect("insert");
    let e = s.simple_query("ALTER TABLE fk2 ADD COLUMN z int").expect_err("pending events");
    assert_eq!(e.message, "cannot ALTER TABLE \"fk2\" because it has pending trigger events");
    s.simple_query("ROLLBACK").expect("rollback");
}
