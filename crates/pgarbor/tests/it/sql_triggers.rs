//! Trigger firing order and the paths the recorded cases do not reach. Expected results are
//! PostgreSQL 18.6's.
use crate::support;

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

fn copy_in(s: &mut Session, sql: &str, data: &str) {
    let channel = pgarbor::MemChannel { input: Some(data.as_bytes().to_vec()), output: Vec::new() };
    s.set_copy_channel(Some(Box::new(channel)));
    execute(s, sql);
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
    execute(&mut s, "SET session_replication_role = replica; INSERT INTO t VALUES (3)");
    assert!(log(&mut s).is_empty());
}

#[test]
fn disabling_the_triggers_of_a_partition_leaves_its_siblings_checked() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE r(id int PRIMARY KEY);
         CREATE TABLE f(k int, x int REFERENCES r) PARTITION BY LIST (k);
         CREATE TABLE f1 PARTITION OF f FOR VALUES IN (1);
         CREATE TABLE f2 PARTITION OF f FOR VALUES IN (2);
         ALTER TABLE f1 DISABLE TRIGGER ALL;
         INSERT INTO f VALUES (1, 99)",
    );
    let missing = |s: &mut Session, k: i32| s.simple_query(&format!("INSERT INTO f VALUES ({k}, 99)")).is_err();
    assert!(missing(&mut s, 2));
    // The parent switches the partitions it has, unless ONLY; a later one starts enabled.
    execute(&mut s, "ALTER TABLE f DISABLE TRIGGER ALL; CREATE TABLE f3 PARTITION OF f FOR VALUES IN (3)");
    assert!(!missing(&mut s, 1) && !missing(&mut s, 2));
    assert!(missing(&mut s, 3));
    execute(&mut s, "ALTER TABLE f ENABLE TRIGGER ALL");
    assert!(missing(&mut s, 1) && missing(&mut s, 2));
    execute(&mut s, "ALTER TABLE ONLY f DISABLE TRIGGER ALL");
    assert!(missing(&mut s, 1));
}

#[test]
fn disabling_the_triggers_of_a_referenced_partition_stops_only_its_actions() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE r(id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
         CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20);
         CREATE TABLE f(x int REFERENCES r ON DELETE CASCADE);
         INSERT INTO r VALUES (1), (11);
         INSERT INTO f VALUES (1), (11);
         ALTER TABLE r1 DISABLE TRIGGER ALL;
         DELETE FROM r",
    );
    assert_eq!(rows(&mut s, "SELECT x FROM f"), [[Datum::Int4(1)]]);
}

#[test]
fn a_moved_referenced_key_follows_the_triggers_of_the_updated_table() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE r(id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
         CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20);
         CREATE TABLE f(x int REFERENCES r ON UPDATE CASCADE ON DELETE CASCADE);
         INSERT INTO r VALUES (1), (2), (3);
         INSERT INTO f VALUES (1), (2), (3);
         ALTER TABLE r1 DISABLE TRIGGER ALL;
         UPDATE r SET id = 11 WHERE id = 1;
         ALTER TABLE r1 ENABLE TRIGGER ALL;
         ALTER TABLE ONLY r DISABLE TRIGGER ALL;
         UPDATE r SET id = 12 WHERE id = 2;
         ALTER TABLE ONLY r ENABLE TRIGGER ALL;
         SET session_replication_role = replica;
         UPDATE r SET id = 13 WHERE id = 3",
    );
    assert_eq!(rows(&mut s, "SELECT x FROM f ORDER BY x"), [[Datum::Int4(2)], [Datum::Int4(3)], [Datum::Int4(11)]]);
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
fn suppress_redundant_updates_ignores_uncomputed_generated_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE d(gone int, a int, b int GENERATED ALWAYS AS (a * 2) STORED);
         ALTER TABLE d DROP COLUMN gone;
         CREATE TRIGGER quiet BEFORE UPDATE ON d FOR EACH ROW
           EXECUTE FUNCTION suppress_redundant_updates_trigger();
         INSERT INTO d VALUES (1)",
    );
    assert_eq!(rows(&mut s, "UPDATE d SET a = 1 RETURNING a, b"), Vec::<Vec<Datum>>::new());
    assert_eq!(rows(&mut s, "UPDATE d SET a = 2 RETURNING a, b"), vec![vec![Datum::Int4(2), Datum::Int4(4)]]);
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

#[test]
fn search_and_cycle_names_and_values_may_hold_the_marker_separators() {
    let (_db, mut s) = setup();
    let ordered = "WITH RECURSIVE w(\"i\x1fd\") AS (SELECT 1 UNION ALL SELECT \"i\x1fd\" + 1 FROM w WHERE \"i\x1fd\" < 2)
                   SEARCH DEPTH FIRST BY \"i\x1fd\" SET \"a\x1f\x1eb\x1b1\" SELECT \"i\x1fd\" FROM w ORDER BY \"a\x1f\x1eb\x1b1\"";
    assert_eq!(rows(&mut s, ordered), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    let walk = "WITH RECURSIVE w(id) AS (SELECT 1 UNION ALL SELECT 3 - id FROM w)
                CYCLE id SET \"m\x1fk\" TO '\x1fy' DEFAULT '\x1en' USING \"p\x1eh\"
                SELECT \"m\x1fk\" FROM w ORDER BY cardinality(\"p\x1eh\")";
    let marks: Vec<_> = ["\x1en", "\x1en", "\x1fy"].iter().map(|m| vec![Datum::text(*m)]).collect();
    assert_eq!(rows(&mut s, walk), marks);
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

#[test]
fn generated_column_triggers_match_updates_and_conflicts() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int primary key, a int, unrelated int, g int generated always as (a+1) stored);
        INSERT INTO t VALUES (1,1,0);
        CREATE TRIGGER r AFTER UPDATE OF g ON t FOR EACH ROW EXECUTE FUNCTION note();
        CREATE TRIGGER st AFTER UPDATE OF g ON t FOR EACH STATEMENT EXECUTE FUNCTION note()");
    execute(&mut s, "UPDATE t SET a=2");
    assert_eq!(log(&mut s), ["t AFTER ROW UPDATE", "t AFTER STATEMENT UPDATE"]);
    execute(&mut s, "UPDATE t SET unrelated=1");
    assert!(log(&mut s).is_empty());
    execute(&mut s, "INSERT INTO t(id,a,unrelated) VALUES (1,3,0) ON CONFLICT(id) DO UPDATE SET a=excluded.a");
    assert_eq!(log(&mut s), ["t AFTER ROW UPDATE", "t AFTER STATEMENT UPDATE"]);
}

#[test]
fn unrelated_assignments_do_not_match_generated_column_triggers() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(id int primary key, a int, b int, g int generated always as (b*2) stored);
        INSERT INTO t VALUES (1,1,1);
        CREATE TRIGGER r AFTER UPDATE OF g ON t FOR EACH ROW EXECUTE FUNCTION note();
        CREATE TRIGGER st AFTER UPDATE OF g ON t FOR EACH STATEMENT EXECUTE FUNCTION note()");
    let conflict = "INSERT INTO t(id,a,b) VALUES (1,2,3) ON CONFLICT(id) DO UPDATE SET a=excluded.a";
    execute(&mut s, conflict);
    assert!(log(&mut s).is_empty());
    execute(&mut s, "INSERT INTO t(id,a,b) VALUES (1,2,3) ON CONFLICT(id) DO UPDATE SET b=excluded.b");
    assert_eq!(log(&mut s), ["t AFTER ROW UPDATE", "t AFTER STATEMENT UPDATE"]);
    execute(&mut s, "CREATE TRIGGER off BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
        ALTER TABLE t DISABLE TRIGGER off");
    for sql in [conflict, "UPDATE t SET a=5"] {
        execute(&mut s, sql);
        assert_eq!(log(&mut s), ["t AFTER ROW UPDATE", "t AFTER STATEMENT UPDATE"], "{sql}");
    }
}

#[test]
fn stored_generated_columns_are_computed_from_the_row_before_insert_triggers_return() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE FUNCTION repair() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN
            INSERT INTO log(m) VALUES (NEW::text);
            IF NEW.a = 0 THEN NEW.a := 1; END IF;
            NEW.g := 99;
            NEW.v := 99;
            RETURN NEW;
          END $$;
        CREATE TABLE t(a int primary key, g int generated always as (10/a) stored,
                       v int generated always as (a+1) virtual);
        CREATE TRIGGER fix BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION repair()");
    let fixed = vec![vec![Datum::Int4(1), Datum::Int4(10), Datum::Int4(2)]];
    for sql in ["INSERT INTO t(a) VALUES (0)", "INSERT INTO t(a) VALUES (0) ON CONFLICT DO NOTHING"] {
        execute(&mut s, sql);
        assert_eq!(log(&mut s), ["(0,,)"], "{sql}");
        assert_eq!(rows(&mut s, "SELECT * FROM t"), fixed, "{sql}");
        execute(&mut s, "DELETE FROM t");
    }
    copy_in(&mut s, "COPY t(a) FROM STDIN", "0\n");
    assert_eq!(log(&mut s), ["(0,,)"]);
    assert_eq!(rows(&mut s, "SELECT * FROM t"), fixed);
    execute(&mut s, "CREATE TABLE p(a int, g int generated always as (10/a) stored) PARTITION BY RANGE(a);
        CREATE TABLE c PARTITION OF p FOR VALUES FROM (0) TO (10);
        CREATE TRIGGER once BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION note()");
    copy_in(&mut s, "COPY p(a) FROM STDIN", "2\n");
    assert_eq!(log(&mut s), ["c BEFORE ROW INSERT"]);
    assert_eq!(rows(&mut s, "SELECT * FROM p"), vec![vec![Datum::Int4(2), Datum::Int4(5)]]);
}

#[test]
fn before_delete_trigger_runs_on_generated_column_table() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int, g int generated always as (a+1) stored);
        INSERT INTO t(a) VALUES (1);
        CREATE TRIGGER bd BEFORE DELETE ON t FOR EACH ROW EXECUTE FUNCTION note();
        DELETE FROM t");
    assert_eq!(log(&mut s), ["t BEFORE ROW DELETE"]);
    assert!(rows(&mut s, "SELECT * FROM t").is_empty());
}

#[test]
fn merge_ignores_truncate_statement_triggers() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int);
        CREATE TRIGGER trunc AFTER TRUNCATE ON t FOR EACH STATEMENT EXECUTE FUNCTION note();
        MERGE INTO t USING (VALUES (1)) v(a) ON t.a = v.a WHEN NOT MATCHED THEN INSERT VALUES (v.a)");
    assert!(log(&mut s).is_empty());
    assert_eq!(rows(&mut s, "SELECT a FROM t"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn a_later_writer_of_the_table_replaces_the_after_statement_triggers() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a int, b int, c int);
        INSERT INTO t VALUES (1,1,0), (2,2,0);
        CREATE TRIGGER ra AFTER UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
        CREATE TRIGGER sa AFTER UPDATE OF a ON t FOR EACH STATEMENT EXECUTE FUNCTION note();
        CREATE TRIGGER sb AFTER UPDATE OF b ON t FOR EACH STATEMENT EXECUTE FUNCTION note()");
    let row = "t AFTER ROW UPDATE";
    // `sa`, queued by the CTE, must not stay ahead of the outer UPDATE's row.
    execute(&mut s, "WITH w AS (UPDATE t SET a = a WHERE a = 1 RETURNING *)
        UPDATE t SET b = b FROM (SELECT count(*) FROM w) x WHERE a = 2");
    assert_eq!(log(&mut s), [row, row, "t AFTER STATEMENT UPDATE"]);
    // It is cancelled even when the outer UPDATE's columns match no statement trigger.
    execute(&mut s, "WITH w AS (UPDATE t SET a = a WHERE a = 1 RETURNING *)
        UPDATE t SET c = 1 FROM (SELECT count(*) FROM w) x WHERE a = 2");
    assert_eq!(log(&mut s), [row, row]);
}

#[test]
fn referential_actions_fire_statement_triggers_once_per_query() {
    let (_db, mut s) = setup();
    execute(
        &mut s,
        "CREATE TABLE k(id int PRIMARY KEY);
         CREATE TABLE t(r int REFERENCES k ON UPDATE CASCADE ON DELETE CASCADE);
         CREATE TRIGGER bs BEFORE UPDATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER a_s AFTER UPDATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER ar AFTER UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER kas AFTER UPDATE OR DELETE ON k FOR EACH STATEMENT EXECUTE FUNCTION note();
         INSERT INTO k VALUES (1), (2), (3);
         INSERT INTO t VALUES (1), (2)",
    );
    execute(&mut s, "UPDATE k SET id = id + 10 WHERE id < 3");
    assert_eq!(
        log(&mut s),
        ["t BEFORE STATEMENT UPDATE", "k AFTER STATEMENT UPDATE", "t AFTER ROW UPDATE",
         "t AFTER ROW UPDATE", "t AFTER STATEMENT UPDATE"]
    );
    // No referencing row: the action still is a statement on the referencing table.
    execute(&mut s, "DELETE FROM k WHERE id = 3");
    assert_eq!(log(&mut s), ["t BEFORE STATEMENT DELETE", "k AFTER STATEMENT DELETE", "t AFTER STATEMENT DELETE"]);
    // A self-referencing key: the action shares the statement's own calls.
    execute(
        &mut s,
        "CREATE TABLE n(id int PRIMARY KEY, up int REFERENCES n ON DELETE CASCADE);
         CREATE TRIGGER bs BEFORE DELETE ON n FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER a_s AFTER DELETE ON n FOR EACH STATEMENT EXECUTE FUNCTION note();
         INSERT INTO n VALUES (1, NULL), (2, 1), (3, 2)",
    );
    execute(&mut s, "DELETE FROM n WHERE id = 1");
    assert_eq!(log(&mut s), ["n BEFORE STATEMENT DELETE", "n AFTER STATEMENT DELETE"]);
    // The next statement starts over.
    execute(&mut s, "DELETE FROM n");
    assert_eq!(log(&mut s), ["n BEFORE STATEMENT DELETE", "n AFTER STATEMENT DELETE"]);
}

#[test]
fn a_relation_in_another_database_is_refused_even_with_if_exists() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(v int);
        CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION note();
        CREATE POLICY pol ON t USING (true)");
    for (sql, name) in [
        ("DROP TRIGGER tr ON other_db.public.t", "other_db.public.t"),
        ("DROP TRIGGER IF EXISTS tr ON other_db.public.t", "other_db.public.t"),
        ("DROP TRIGGER IF EXISTS tr ON other_db.nosch.nope", "other_db.nosch.nope"),
        ("COMMENT ON TRIGGER tr ON other_db.public.t IS 'x'", "other_db.public.t"),
        ("CREATE TRIGGER u BEFORE INSERT ON other_db.public.t EXECUTE FUNCTION note()", "other_db.public.t"),
        ("ALTER TRIGGER tr ON other_db.public.t RENAME TO u", "other_db.public.t"),
        ("DROP POLICY IF EXISTS pol ON other_db.public.t", "other_db.public.t"),
        ("ALTER POLICY pol ON other_db.public.t USING (false)", "other_db.public.t"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.sqlstate.0, *b"0A000", "{sql}");
        assert_eq!(e.message, format!("cross-database references are not implemented: \"{name}\""), "{sql}");
    }
    execute(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(log(&mut s), ["t BEFORE ROW INSERT"]);
}
