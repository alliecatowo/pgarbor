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
fn update_through_a_view_with_instead_of_trigger_does_not_touch_the_base_table() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE base(id int); INSERT INTO base VALUES (1);
         CREATE VIEW v AS SELECT id FROM base;
         CREATE TRIGGER vu INSTEAD OF UPDATE ON v FOR EACH ROW EXECUTE FUNCTION note()",
    );
    execute(&mut s, "UPDATE v SET id = 2");
    assert_eq!(rows(&mut s, "SELECT id FROM base"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn suppress_redundant_updates_keeps_columns_after_a_dropped_one_in_place() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE d(gone int, a int, b int); ALTER TABLE d DROP COLUMN gone;
         CREATE TRIGGER s BEFORE UPDATE ON d FOR EACH ROW
           EXECUTE FUNCTION suppress_redundant_updates_trigger();
         INSERT INTO d VALUES (1, 2); UPDATE d SET a = 3",
    );
    assert_eq!(rows(&mut s, "SELECT a, b FROM d"), vec![vec![Datum::Int4(3), Datum::Int4(2)]]);
}

#[test]
fn suppress_redundant_updates_keeps_columns_aligned_after_a_drop() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE d(gone int, a int, b int);
         ALTER TABLE d DROP COLUMN gone;
         CREATE TRIGGER quiet BEFORE UPDATE ON d FOR EACH ROW
           EXECUTE FUNCTION suppress_redundant_updates_trigger();
         INSERT INTO d VALUES (1, 2);
         UPDATE d SET b = 3",
    );
    assert_eq!(rows(&mut s, "SELECT a, b FROM d"), vec![vec![Datum::Int4(1), Datum::Int4(3)]]);
}

#[test]
fn tsvector_update_trigger_rebuilds_after_a_dropped_column() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE m(gone int, body text, tsv tsvector);
         ALTER TABLE m DROP COLUMN gone;
         CREATE TRIGGER idx BEFORE INSERT OR UPDATE ON m FOR EACH ROW
           EXECUTE FUNCTION tsvector_update_trigger(tsv, 'pg_catalog.simple', body);
         INSERT INTO m(body) VALUES ('a');
         UPDATE m SET body = 'b c'",
    );
    let found = rows(&mut s, "SELECT body, tsv::text FROM m");
    assert_eq!(found, vec![vec![Datum::Text("b c".into()), Datum::Text("'b':1 'c':2".into())]]);
}

#[test]
fn instead_of_triggers_receive_the_rows_an_update_or_delete_reads_from_a_view() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base(id int, n int);
         INSERT INTO base VALUES (1, 10), (2, 20);
         CREATE VIEW totals AS SELECT id, sum(n)::int AS total FROM base GROUP BY id;
         CREATE FUNCTION write_total() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             IF TG_OP = 'DELETE' THEN DELETE FROM base WHERE id = OLD.id; RETURN OLD; END IF;
             UPDATE base SET n = NEW.total WHERE id = OLD.id; RETURN NEW;
           END $$;
         CREATE TRIGGER t INSTEAD OF UPDATE OR DELETE ON totals FOR EACH ROW EXECUTE FUNCTION write_total();
         UPDATE totals SET total = total + 1 WHERE id = 1",
    );
    let found = rows(&mut s, "DELETE FROM totals WHERE total = 20 RETURNING id");
    assert_eq!(found, vec![vec![Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "SELECT id, n FROM base"), vec![vec![Datum::Int4(1), Datum::Int4(11)]]);
}

#[test]
fn recursive_search_and_cycle_clauses_add_their_columns() {
    let (_db, mut s) = setup();
    let walk = "WITH RECURSIVE w(id) AS (SELECT 1 UNION ALL SELECT 3 - id FROM w)
                CYCLE id SET looped USING path SELECT id FROM w WHERE NOT looped ORDER BY id";
    assert_eq!(rows(&mut s, walk), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    let ordered = "WITH RECURSIVE w(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM w WHERE id < 3)
                   SEARCH DEPTH FIRST BY id SET seq, t AS (SELECT 1) SELECT id FROM w ORDER BY seq";
    assert_eq!(rows(&mut s, ordered), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(3)]]);
}
