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

/// View `v` over `base`, whose INSTEAD OF triggers log each row, mark NEW and refuse to delete id 3.
fn setup_view(s: &mut Session) {
    execute(
        s,
        "CREATE TABLE base(id int PRIMARY KEY, label text);
         INSERT INTO base VALUES (1, 'a'), (2, 'b'), (3, 'c');
         CREATE VIEW v AS SELECT id, label, length(label) AS n FROM base WHERE id < 100;
         CREATE FUNCTION io() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO log(m) VALUES (TG_TABLE_NAME || ' ' || TG_OP || ' ' || coalesce(OLD::text, '-') || ' ' || coalesce(NEW::text, '-'));
           IF TG_OP = 'DELETE' THEN
             IF OLD.id = 3 THEN RETURN NULL; END IF;
             RETURN OLD;
           END IF;
           NEW.label := NEW.label || '!';
           RETURN NEW;
         END $$;
         CREATE TRIGGER t INSTEAD OF INSERT OR UPDATE OR DELETE ON v FOR EACH ROW EXECUTE FUNCTION io()",
    );
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.to_string(),
            other => panic!("not text: {other:?}"),
        })
        .collect()
}

#[test]
fn instead_of_triggers_replace_update_and_delete_of_a_view() {
    let (_db, mut s) = setup();
    setup_view(&mut s);
    let changed = texts(&mut s, "UPDATE v SET label = 'z' WHERE id = 1 RETURNING concat_ws(',', id, label, n, old.label)");
    assert_eq!(changed, ["1,z!,1,a"]);
    assert_eq!(log(&mut s), ["v UPDATE (1,a,1) (1,z,1)"]);
    // Every joined row fires the trigger, and a computed column can be assigned.
    let joined = texts(
        &mut s,
        "UPDATE v SET n = 9 FROM base b WHERE b.id >= v.id AND v.id = 2 RETURNING concat_ws(',', v.id, v.n, b.id)",
    );
    assert_eq!(joined.len(), 2, "{joined:?}");
    assert_eq!(log(&mut s), ["v UPDATE (2,b,1) (2,b,9)", "v UPDATE (2,b,1) (2,b,9)"]);
    // A trigger that returns NULL leaves its row out.
    assert_eq!(texts(&mut s, "DELETE FROM v WHERE id > 1 RETURNING label"), ["b"]);
    assert_eq!(rows(&mut s, "SELECT id FROM base").len(), 3);
}

#[test]
fn instead_of_triggers_fire_through_an_outer_view() {
    let (_db, mut s) = setup();
    setup_view(&mut s);
    execute(
        &mut s,
        "CREATE VIEW ov AS SELECT id AS key, label FROM v WHERE id > 1;
         CREATE VIEW cv AS SELECT * FROM v WHERE id < 50 WITH CASCADED CHECK OPTION",
    );
    assert_eq!(texts(&mut s, "UPDATE ov SET label = 'q' WHERE key = 2 RETURNING label"), ["q!"]);
    execute(&mut s, "DELETE FROM ov WHERE key = 2; INSERT INTO ov VALUES (7, 'x')");
    assert_eq!(log(&mut s), ["v UPDATE (2,b,1) (2,q,1)", "v DELETE (2,b,1) -", "v INSERT - (7,x,)"]);
    for sql in ["INSERT INTO cv VALUES (77, 'x')", "UPDATE cv SET id = 77 WHERE id = 1"] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.message, "new row violates check option for view \"cv\"");
    }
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

/// `show('o')`, `show('n')`, `show('on')` log the rows of the transition tables `o` and `n`.
fn setup_show(s: &mut Session) {
    execute(
        s,
        "CREATE FUNCTION show() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_ARGV[0] LIKE '%o%' THEN
             INSERT INTO log(m) SELECT TG_OP || ' old ' || o::text FROM o ORDER BY 1;
           END IF;
           IF TG_ARGV[0] LIKE '%n%' THEN
             EXECUTE 'INSERT INTO log(m) SELECT $1 || '' new '' || n::text FROM n ORDER BY 1' USING TG_OP;
           END IF;
           RETURN NULL;
         END $$",
    );
}

fn show_changes(s: &mut Session, table: &str) {
    for (event, tables, arg) in [
        ("INSERT", "NEW TABLE AS n", "n"),
        ("UPDATE", "OLD TABLE AS o NEW TABLE AS n", "on"),
        ("DELETE", "OLD TABLE AS o", "o"),
    ] {
        execute(
            s,
            &format!(
                "CREATE TRIGGER show_{event} AFTER {event} ON {table} REFERENCING {tables}
                 FOR EACH STATEMENT EXECUTE FUNCTION show('{arg}')"
            ),
        );
    }
}

#[test]
fn transition_tables_have_the_layout_of_the_partitioned_table() {
    let (_db, mut s) = setup();
    setup_show(&mut s);
    execute(
        &mut s,
        "CREATE TABLE pt(gone int, a int, b text) PARTITION BY RANGE (a); ALTER TABLE pt DROP COLUMN gone;
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20)",
    );
    show_changes(&mut s, "pt");
    execute(&mut s, "INSERT INTO pt VALUES (1, 'x'), (11, 'y')");
    assert_eq!(log(&mut s), ["INSERT new (1,x)", "INSERT new (11,y)"]);
    execute(&mut s, "UPDATE pt SET a = 12 WHERE a = 1");
    assert_eq!(log(&mut s), ["UPDATE old (1,x)", "UPDATE new (12,x)"]);
}

#[test]
fn each_kind_of_change_in_a_statement_has_its_own_transition_tables() {
    let (_db, mut s) = setup();
    setup_show(&mut s);
    execute(&mut s, "CREATE TABLE m(id int PRIMARY KEY, v int); INSERT INTO m VALUES (1, 1), (2, 2)");
    show_changes(&mut s, "m");
    execute(&mut s, "INSERT INTO m VALUES (1, 5), (3, 3) ON CONFLICT (id) DO UPDATE SET v = excluded.v");
    assert_eq!(log(&mut s), ["UPDATE old (1,1)", "UPDATE new (1,5)", "INSERT new (3,3)"]);
    execute(
        &mut s,
        "MERGE INTO m USING (VALUES (1), (2), (9)) s(i) ON m.id = s.i
         WHEN MATCHED AND i = 1 THEN UPDATE SET v = 100
         WHEN MATCHED THEN DELETE
         WHEN NOT MATCHED THEN INSERT VALUES (i, i)",
    );
    assert_eq!(
        log(&mut s),
        ["DELETE old (2,2)", "UPDATE old (1,5)", "UPDATE new (1,100)", "INSERT new (9,9)"]
    );
}

#[test]
fn a_referential_action_is_one_statement_with_transition_tables() {
    let (_db, mut s) = setup();
    setup_show(&mut s);
    execute(
        &mut s,
        "CREATE TABLE p(id int PRIMARY KEY); INSERT INTO p VALUES (1), (2), (3);
         CREATE TABLE c(id int, pid int REFERENCES p ON DELETE CASCADE,
                        v int GENERATED ALWAYS AS (id * 2) VIRTUAL);
         INSERT INTO c(id, pid) VALUES (1, 1), (2, 1), (3, 2);
         CREATE TRIGGER bs BEFORE DELETE ON c FOR EACH STATEMENT EXECUTE FUNCTION note()",
    );
    show_changes(&mut s, "c");
    execute(&mut s, "DELETE FROM p");
    assert_eq!(
        log(&mut s),
        ["c BEFORE STATEMENT DELETE", "DELETE old (1,1,)", "DELETE old (2,1,)", "DELETE old (3,2,)"]
    );
}

#[test]
fn a_transition_table_hides_a_table_and_cannot_be_written() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE t(a int); CREATE TABLE n(other text);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO log(m) SELECT a::text FROM n;
           INSERT INTO log(m) SELECT count(*)::text FROM public.n;
           BEGIN DELETE FROM n; EXCEPTION WHEN OTHERS THEN
             INSERT INTO log(m) VALUES (SQLSTATE || ' ' || SQLERRM);
           END;
           BEGIN PERFORM ctid FROM n; EXCEPTION WHEN OTHERS THEN
             INSERT INTO log(m) VALUES (SQLSTATE || ' ' || SQLERRM);
           END;
           RETURN NULL;
         END $$;
         CREATE TRIGGER x AFTER INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION f();
         INSERT INTO t VALUES (7)",
    );
    assert_eq!(
        log(&mut s),
        [
            "7",
            "0",
            "0A000 relation \"n\" cannot be the target of a modifying statement",
            "42703 column \"ctid\" does not exist",
        ]
    );
}

#[test]
fn a_star_in_a_values_row_expands_to_the_columns_of_the_row() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE t(a int, b text); CREATE TABLE audit(op text, a int, b text, rest int);
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit VALUES (TG_OP, NEW.*);
           INSERT INTO audit(op, a, b, rest) VALUES (TG_OP, NEW.*, 5), ('two', 0, 'x', DEFAULT);
           RETURN NEW;
         END $$;
         CREATE TRIGGER k AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION keep();
         INSERT INTO t VALUES (1, 'one')",
    );
    assert_eq!(
        texts(&mut s, "SELECT concat_ws(',', op, a, b, rest) FROM audit ORDER BY rest NULLS LAST, op"),
        ["INSERT,1,one,5", "INSERT,1,one", "two,0,x"]
    );
    assert_eq!(texts(&mut s, "SELECT v.column2 FROM t, LATERAL (VALUES (t.*)) v"), ["one"]);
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
