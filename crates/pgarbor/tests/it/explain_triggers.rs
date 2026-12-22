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

#[test]
fn each_part_of_a_statement_counts_its_own_triggers() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN coalesce(new, old); END $$;
         CREATE TABLE tt(a int, b int);
         CREATE TRIGGER b1 BEFORE INSERT OR UPDATE OR DELETE ON tt FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER a1 AFTER INSERT OR UPDATE OR DELETE ON tt FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER s1 BEFORE INSERT OR UPDATE OR DELETE ON tt FOR EACH STATEMENT EXECUTE FUNCTION tf();
         CREATE TRIGGER z1 AFTER INSERT OR UPDATE OR DELETE ON tt FOR EACH STATEMENT EXECUTE FUNCTION tf();
         CREATE TABLE ip(a int, b int);
         CREATE TABLE ic() INHERITS (ip);
         INSERT INTO ip VALUES (1, 1), (2, 2);
         INSERT INTO ic VALUES (3, 3);
         CREATE TRIGGER ipb BEFORE UPDATE OR INSERT ON ip FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER ipa AFTER UPDATE OR INSERT ON ip FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER ips BEFORE UPDATE OR INSERT ON ip FOR EACH STATEMENT EXECUTE FUNCTION tf();
         CREATE TRIGGER icb BEFORE UPDATE ON ic FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER ica AFTER UPDATE ON ic FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TABLE pt(a int, b int) PARTITION BY LIST (a);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2);
         CREATE TRIGGER ptb BEFORE INSERT OR UPDATE ON pt FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER pta AFTER INSERT OR UPDATE ON pt FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TRIGGER ptc AFTER INSERT OR UPDATE ON pt FOR EACH STATEMENT EXECUTE FUNCTION tf();",
    )
    .expect("setup");
    let statements: &[(&str, &[&str])] = &[
        (
            "WITH x AS (INSERT INTO tt VALUES (1, 1), (2, 2) RETURNING a) INSERT INTO tt SELECT a + 10, 1 FROM x",
            &["a1 on tt: calls=4", "b1 on tt: calls=2", "z1 on tt: calls=1", "b1 on tt: calls=2", "s1 on tt: calls=1"],
        ),
        (
            "WITH x AS (INSERT INTO tt VALUES (5, 5)) UPDATE tt SET b = b + 1",
            &[
                "a1 on tt: calls=5",
                "b1 on tt: calls=1",
                "s1 on tt: calls=1",
                "z1 on tt: calls=2",
                "b1 on tt: calls=4",
                "s1 on tt: calls=1",
            ],
        ),
        (
            "WITH x AS (DELETE FROM tt WHERE a = 1 RETURNING a), y AS (INSERT INTO tt VALUES (6, 6)) SELECT * FROM x",
            &[
                "a1 on tt: calls=2",
                "b1 on tt: calls=1",
                "s1 on tt: calls=1",
                "z1 on tt: calls=2",
                "b1 on tt: calls=1",
                "s1 on tt: calls=1",
            ],
        ),
        // The parent is there as the table named and as one of those that hold the rows.
        (
            "UPDATE ip SET b = b + 1",
            &["ipa on ip: calls=2", "ips on ip: calls=1", "ipb on ip: calls=2", "icb on ic: calls=1", "ica on ic: calls=1"],
        ),
        ("UPDATE ip SET b = b + 1 WHERE a = 3", &["ips on ip: calls=1", "icb on ic: calls=1", "ica on ic: calls=1"]),
        ("UPDATE ip SET b = 1 WHERE false", &["ips on ip: calls=1"]),
        ("UPDATE pt SET b = 1 WHERE a = 7", &["ptc: calls=1"]),
        (
            "INSERT INTO pt VALUES (1, 1), (2, 2), (1, 3)",
            &[
                "ptc on pt: calls=1",
                "ptb on pt1: calls=2",
                "ptb on pt2: calls=1",
                "pta on pt1: calls=2",
                "pta on pt2: calls=1",
            ],
        ),
        (
            "UPDATE pt SET b = b + 1",
            &[
                "ptc on pt: calls=1",
                "ptb on pt1: calls=2",
                "ptb on pt2: calls=1",
                "pta on pt1: calls=2",
                "pta on pt2: calls=1",
            ],
        ),
        (
            "WITH x AS (INSERT INTO pt VALUES (1, 9)) INSERT INTO pt VALUES (1, 8), (2, 8)",
            &[
                "ptc on pt: calls=1",
                "ptb on pt1: calls=1",
                "ptb on pt2: calls=1",
                "ptb on pt1: calls=1",
                "pta on pt1: calls=2",
                "pta on pt2: calls=1",
            ],
        ),
    ];
    for (sql, expected) in statements {
        let expected: Vec<String> = expected.iter().map(|line| format!("Trigger {line}")).collect();
        assert_eq!(trigger_lines(&mut s, "", sql), expected, "{sql}");
    }
}

#[test]
fn a_row_of_this_transaction_is_checked_again() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE fkp(id int PRIMARY KEY);
         INSERT INTO fkp VALUES (1), (2);
         CREATE TABLE fkc(id int REFERENCES fkp, y int);
         INSERT INTO fkc VALUES (1, 0), (2, 0)",
    )
    .expect("setup");
    let once = ["Trigger for constraint fkc_id_fkey: calls=1"];
    assert!(trigger_lines(&mut s, "", "UPDATE fkc SET y = 1").is_empty());
    s.simple_query("BEGIN; INSERT INTO fkc VALUES (1, 5), (NULL, 6)").expect("insert");
    assert_eq!(trigger_lines(&mut s, "", "UPDATE fkc SET y = 2"), once);
    // The versions of the last statement are of this transaction too, and those of a subtransaction of it.
    assert_eq!(trigger_lines(&mut s, "", "UPDATE fkc SET y = 3 WHERE id = 2"), once);
    s.simple_query("SAVEPOINT a; INSERT INTO fkc VALUES (2, 7); RELEASE a").expect("insert");
    assert_eq!(trigger_lines(&mut s, "", "UPDATE fkc SET y = 4 WHERE y = 7"), once);
    s.simple_query("COMMIT").expect("commit");
    assert!(trigger_lines(&mut s, "", "UPDATE fkc SET y = 1").is_empty());

    // Without the check of the UPDATE the deferred one of the INSERT finds its row version gone.
    s.simple_query(
        "ALTER TABLE fkc ALTER CONSTRAINT fkc_id_fkey DEFERRABLE INITIALLY DEFERRED;
         BEGIN; INSERT INTO fkc VALUES (9, 0); UPDATE fkc SET y = 1 WHERE id = 9",
    )
    .expect("deferred");
    let err = s.simple_query("COMMIT").expect_err("missing parent");
    assert_eq!(err.message, "insert or update on table \"fkc\" violates foreign key constraint \"fkc_id_fkey\"");
}

#[test]
fn a_system_trigger_has_an_oid_of_its_own() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE ROLE r;
         CREATE TABLE pp(id int PRIMARY KEY DEFERRABLE);
         CREATE TABLE fkp(id int PRIMARY KEY);
         CREATE TABLE fkc(id int REFERENCES fkp);
         ALTER TABLE pp OWNER TO r; ALTER TABLE fkp OWNER TO r; ALTER TABLE fkc OWNER TO r",
    )
    .expect("setup");
    let mut key = |name: &str| match rows(&mut s, &format!("SELECT oid::int8 FROM pg_constraint WHERE conname = '{name}'"))[..] {
        [ref row] => match row[..] {
            [Datum::Int8(oid)] => oid,
            _ => panic!("{row:?}"),
        },
        ref other => panic!("{other:?}"),
    };
    // The triggers are made right after their constraint: DELETE and UPDATE of the referenced table, INSERT and UPDATE.
    let (pk, fk) = (key("pp_pkey"), key("fkc_id_fkey"));
    s.simple_query("SET ROLE r").expect("role");
    for (table, trigger) in [
        ("pp", format!("PK_ConstraintTrigger_{}", pk + 1)),
        ("fkp", format!("RI_ConstraintTrigger_a_{}", fk + 1)),
        ("fkc", format!("RI_ConstraintTrigger_c_{}", fk + 3)),
    ] {
        let err = s.simple_query(&format!("ALTER TABLE {table} DISABLE TRIGGER ALL")).expect_err(table);
        assert_eq!(err.message, format!("permission denied: \"{trigger}\" is a system trigger"));
    }
}
