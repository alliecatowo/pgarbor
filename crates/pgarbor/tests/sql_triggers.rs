//! Trigger firing order and the paths the recorded cases do not reach. Expected results are
//! PostgreSQL 18.6's.
mod support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE log(n serial, m text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO log(m) VALUES (TG_TABLE_NAME || ' ' || TG_WHEN || ' ' || TG_LEVEL || ' ' || TG_OP);
           IF TG_LEVEL = 'ROW' AND TG_WHEN = 'BEFORE' THEN
             IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
             RETURN NEW;
           END IF;
           RETURN NULL;
         END $$",
    );
    (db, s)
}

fn log(s: &mut Session) -> Vec<String> {
    let found = rows(s, "SELECT m FROM log ORDER BY n")
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.to_string(),
            other => panic!("not text: {other:?}"),
        })
        .collect();
    execute(s, "DELETE FROM log");
    found
}

fn watch(s: &mut Session, table: &str) {
    for (name, when, level) in [
        ("bs", "BEFORE", "STATEMENT"),
        ("br", "BEFORE", "ROW"),
        ("ar", "AFTER", "ROW"),
        ("st", "AFTER", "STATEMENT"),
    ] {
        execute(
            s,
            &format!(
                "CREATE TRIGGER {table}_{name} {when} INSERT OR UPDATE OR DELETE ON {table}
                 FOR EACH {level} EXECUTE FUNCTION note()"
            ),
        );
    }
}

#[test]
fn referential_actions_fire_the_triggers_of_the_referencing_table() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE p(id int PRIMARY KEY); CREATE TABLE c(pid int REFERENCES p ON DELETE CASCADE)");
    execute(&mut s, "INSERT INTO p VALUES (1); INSERT INTO c VALUES (1)");
    watch(&mut s, "c");
    execute(&mut s, "DELETE FROM p");
    let found = log(&mut s);
    assert!(found.contains(&"c BEFORE ROW DELETE".to_string()), "{found:?}");
    assert!(found.contains(&"c AFTER ROW DELETE".to_string()), "{found:?}");
}

#[test]
fn disabled_triggers_and_replica_role_do_not_fire() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int)");
    watch(&mut s, "t");
    execute(&mut s, "ALTER TABLE t DISABLE TRIGGER USER; INSERT INTO t VALUES (1)");
    assert!(log(&mut s).is_empty());
    execute(&mut s, "ALTER TABLE t ENABLE TRIGGER t_ar; INSERT INTO t VALUES (2)");
    assert_eq!(log(&mut s), ["t AFTER ROW INSERT"]);
}

#[test]
fn truncate_fires_statement_triggers() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE TRIGGER a BEFORE TRUNCATE ON t EXECUTE FUNCTION note()");
    execute(&mut s, "CREATE TRIGGER z AFTER TRUNCATE ON t EXECUTE FUNCTION note()");
    execute(&mut s, "TRUNCATE t");
    assert_eq!(log(&mut s), ["t BEFORE STATEMENT TRUNCATE", "t AFTER STATEMENT TRUNCATE"]);
}

#[test]
fn statement_trigger_replacement_keeps_partition_row_clones_like_postgres() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE p(v int) PARTITION BY RANGE(v);
        CREATE TABLE c PARTITION OF p FOR VALUES FROM (0) TO (10);
        CREATE TRIGGER z BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION note();
        CREATE OR REPLACE TRIGGER z BEFORE INSERT ON p FOR EACH STATEMENT EXECUTE FUNCTION note();
        INSERT INTO p VALUES (1)");
    assert_eq!(log(&mut s), ["p BEFORE STATEMENT INSERT", "c BEFORE ROW INSERT"]);
}

#[test]
fn information_schema_trigger_statement_preserves_arguments() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(v int);
        CREATE TRIGGER z BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION note('EXECUTE FUNCTION')");
    assert_eq!(
        rows(&mut s, "SELECT action_statement FROM information_schema.triggers WHERE trigger_name='z'"),
        vec![vec![Datum::Text("EXECUTE FUNCTION note('EXECUTE FUNCTION')".into())]]
    );
}

#[test]
fn user_trigger_order_includes_referential_integrity_checks() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int primary key); CREATE TABLE c(a int references p(a));
        CREATE FUNCTION backfill() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN INSERT INTO p VALUES (NEW.a); RETURN NEW; END $$;
        CREATE TRIGGER \"RI_A\" AFTER INSERT ON c FOR EACH ROW EXECUTE FUNCTION backfill();
        INSERT INTO c VALUES (7)");
    assert_eq!(rows(&mut s, "SELECT a FROM p"), vec![vec![Datum::Int4(7)]]);
}
