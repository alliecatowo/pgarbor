use crate::support;

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn quoted_table_identifiers_do_not_collide_during_apply() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, r#"CREATE SCHEMA a; CREATE SCHEMA "a.b"; CREATE TABLE a."b.c"(id int PRIMARY KEY, v int); CREATE TABLE "a.b".c(id int PRIMARY KEY, v int); INSERT INTO a."b.c" VALUES(1,10)"#);
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), r#"UPDATE a."b.c" SET v=11"#);
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, r#"SELECT v FROM a."b.c""#), vec![vec![Datum::Int4(11)]]);
}

#[test]
fn generated_primary_key_columns_are_read_but_not_assigned() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(bucket int, id int, g int GENERATED ALWAYS AS (id + 1) STORED, v int, PRIMARY KEY(bucket,g)); INSERT INTO t VALUES(1,1,DEFAULT,10),(1,2,DEFAULT,20)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "UPDATE t SET v=21 WHERE id=2");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, "SELECT g,v FROM t ORDER BY g"), vec![vec![Datum::Int4(2), Datum::Int4(10)], vec![Datum::Int4(3), Datum::Int4(21)]]);
}

#[test]
fn self_referencing_inserts_are_replayed_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY, peer_id int REFERENCES t(id))");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "INSERT INTO t VALUES(1,2),(2,1)");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(report.inserted, 2);
    assert_eq!(rows(&mut main, "SELECT id,peer_id FROM t ORDER BY id"), vec![vec![Datum::Int4(1),Datum::Int4(2)],vec![Datum::Int4(2),Datum::Int4(1)]]);
}

#[test]
fn deferred_constraints_are_checked_before_sequences_are_advanced() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE seq; CREATE TABLE t(id int PRIMARY KEY, v int UNIQUE DEFERRABLE INITIALLY DEFERRED)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "INSERT INTO t VALUES(1,10); SELECT nextval('seq'); SELECT nextval('seq')");
    execute(&mut main, "INSERT INTO t VALUES(2,10)");
    for dry_run in [true, false] {
        let err = db.apply_branch("feat", dry_run).expect_err("deferred unique violation");
        assert_eq!(err.sqlstate.code(), "23505");
        assert_eq!(rows(&mut main, "SELECT last_value,is_called FROM seq"), vec![vec![Datum::Int8(1),Datum::Bool(false)]]);
        assert_eq!(rows(&mut main, "SELECT id FROM t"), vec![vec![Datum::Int4(2)]]);
    }
}

#[test]
fn numeric_primary_key_representation_is_an_update() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(id numeric PRIMARY KEY); CREATE TABLE ref(id numeric REFERENCES t(id)); INSERT INTO t VALUES(1); INSERT INTO ref VALUES(1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "UPDATE t SET id=1.0");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!((report.updated, report.inserted, report.deleted), (1,0,0));
    assert_eq!(rows(&mut main, "SELECT id::text FROM t"), vec![vec![Datum::text("1.0")]]);
}

#[test]
fn cycling_sequence_advanced_equally_on_both_sides_is_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE seq CYCLE");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "SELECT nextval('seq')");
    execute(&mut main, "SELECT nextval('seq')");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(!report.applied);
    assert_eq!(report.conflicts, vec!["cycling sequence public.seq advanced on both sides".to_string()]);
}

#[test]
fn rows_referring_to_each_other_are_deleted_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(a int, b int, peer_a int, peer_b int, PRIMARY KEY (a, b), \
        FOREIGN KEY (peer_a, peer_b) REFERENCES t(a, b)); \
        CREATE TABLE x(id int PRIMARY KEY, y_id int); CREATE TABLE y(id int PRIMARY KEY, x_id int REFERENCES x(id)); \
        INSERT INTO t VALUES (1,1,2,2), (2,2,1,1), (3,3,NULL,NULL); \
        INSERT INTO x VALUES (1,1); INSERT INTO y VALUES (1,1); \
        ALTER TABLE x ADD FOREIGN KEY (y_id) REFERENCES y(id)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM t WHERE a < 3; \
        WITH gone AS (DELETE FROM x RETURNING id), other AS (DELETE FROM y RETURNING id) SELECT count(*) FROM gone");
    for dry_run in [true, false] {
        let report = db.apply_branch("feat", dry_run).unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        assert_eq!(report.deleted, 4);
    }
    assert_eq!(rows(&mut main, "SELECT a FROM t"), vec![vec![Datum::Int4(3)]]);
    assert_eq!(rows(&mut main, "SELECT (SELECT count(*) FROM x) + (SELECT count(*) FROM y)"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn swapped_unique_values_are_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE p(id int PRIMARY KEY); INSERT INTO p VALUES (0); \
        CREATE TABLE t(id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n int REFERENCES p, u int UNIQUE, \
            g int GENERATED ALWAYS AS (u * 10) STORED); \
        CREATE TABLE child(t_id int REFERENCES t); \
        INSERT INTO t(n, u) VALUES (0, 1), (0, 2); INSERT INTO child VALUES (1), (2)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "UPDATE t SET u = 3 WHERE id = 1; UPDATE t SET u = 1 WHERE id = 2; \
        UPDATE t SET u = 2 WHERE id = 1");
    for dry_run in [true, false] {
        let report = db.apply_branch("feat", dry_run).unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        assert_eq!((report.inserted, report.updated, report.deleted), (0, 2, 0));
    }
    assert_eq!(rows(&mut main, "SELECT id,u,g FROM t ORDER BY id"), vec![
        vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(20)],
        vec![Datum::Int4(2), Datum::Int4(1), Datum::Int4(10)],
    ]);
}

#[test]
fn unique_swap_never_applies_a_referential_action() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY, u int UNIQUE); \
        CREATE TABLE child(t_id int REFERENCES t ON DELETE CASCADE); \
        INSERT INTO t VALUES (1, 1), (2, 2); INSERT INTO child VALUES (1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "UPDATE t SET u = 3 WHERE id = 1; UPDATE t SET u = 1 WHERE id = 2; \
        UPDATE t SET u = 2 WHERE id = 1");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(!report.applied);
    assert!(report.conflicts.iter().any(|c| c.contains("public.child")), "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, "SELECT t_id FROM child"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn changed_identity_always_values_are_replaced_not_assigned() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY, n int GENERATED ALWAYS AS IDENTITY UNIQUE, v int); \
        CREATE TABLE child(t_id int REFERENCES t); \
        INSERT INTO t(id, v) VALUES (1, 10), (2, 20); INSERT INTO child VALUES (1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM child; DELETE FROM t WHERE id = 1; \
        INSERT INTO t(id, n, v) OVERRIDING SYSTEM VALUE VALUES (1, 7, 10); INSERT INTO child VALUES (1)");
    for dry_run in [true, false] {
        let report = db.apply_branch("feat", dry_run).unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        assert_eq!((report.inserted, report.updated, report.deleted), (0, 1, 0));
    }
    assert_eq!(rows(&mut main, "SELECT id, n, v FROM t ORDER BY id"), vec![
        vec![Datum::Int4(1), Datum::Int4(7), Datum::Int4(10)],
        vec![Datum::Int4(2), Datum::Int4(2), Datum::Int4(20)],
    ]);
    assert_eq!(rows(&mut main, "SELECT t_id FROM child"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn replay_never_advances_a_sequence_through_set_default() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE s START 100; CREATE TABLE t(id bigint PRIMARY KEY, u int UNIQUE); \
        CREATE TABLE child(id int PRIMARY KEY, t_id bigint DEFAULT nextval('s') REFERENCES t ON DELETE SET DEFAULT); \
        INSERT INTO t VALUES (1, 1), (2, 2), (100, 100); INSERT INTO child VALUES (1, 1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "UPDATE t SET u = 3 WHERE id = 1; UPDATE t SET u = 1 WHERE id = 2; \
        UPDATE t SET u = 2 WHERE id = 1");
    for dry_run in [true, false] {
        let report = db.apply_branch("feat", dry_run).unwrap();
        assert!(!report.applied);
        assert!(report.conflicts.iter().any(|c| c.contains("public.child")), "{:?}", report.conflicts);
        assert_eq!(rows(&mut main, "SELECT last_value, is_called FROM s"), vec![vec![Datum::Int8(100), Datum::Bool(false)]]);
    }
}

#[test]
fn replayed_deletes_leave_sequences_to_the_merge() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE s START 100; CREATE TABLE t(id bigint PRIMARY KEY); \
        CREATE TABLE child(id int PRIMARY KEY, t_id bigint DEFAULT nextval('s') REFERENCES t ON DELETE SET DEFAULT); \
        INSERT INTO t VALUES (1), (100); INSERT INTO child VALUES (1, 1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM t WHERE id = 1");
    let state = "SELECT last_value, is_called FROM s";
    let report = db.apply_branch("feat", true).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, state), vec![vec![Datum::Int8(100), Datum::Bool(false)]]);
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, state), vec![vec![Datum::Int8(100), Datum::Bool(true)]]);
    assert_eq!(rows(&mut main, "SELECT t_id FROM child"), vec![vec![Datum::Int8(100)]]);
}

#[test]
fn apply_drops_values_reserved_by_parent_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE seq CACHE 10; CREATE TABLE t(id bigint PRIMARY KEY DEFAULT nextval('seq'), v int)");
    db.create_branch("feat", "main").unwrap();
    // Both sides hand out values from 1: the parent keeps 2..10 reserved in its session.
    assert_eq!(rows(&mut main, "SELECT nextval('seq')"), vec![vec![Datum::Int8(1)]]);
    execute(&mut session(&db, "feat"), "INSERT INTO t(v) VALUES(1),(2)");
    assert!(!db.apply_branch("feat", true).unwrap().applied);
    // A dry run keeps the reservation.
    assert_eq!(rows(&mut main, "SELECT nextval('seq')"), vec![vec![Datum::Int8(2)]]);
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    execute(&mut main, "INSERT INTO t(v) VALUES(3)");
    assert_eq!(rows(&mut main, "SELECT id FROM t ORDER BY id"), vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)], vec![Datum::Int8(11)]]);
}

#[test]
fn a_child_moved_off_a_deleted_parent_survives_the_cascade() {
    // The second case needs the new parent inserted before the child can move to it.
    for (on_branch, parent) in [("", 2), ("INSERT INTO p VALUES(3); ", 3)] {
        for action in ["CASCADE", "SET NULL"] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
            let mut main = session(&db, "main");
            execute(&mut main, &format!("CREATE TABLE p(id int PRIMARY KEY); CREATE TABLE c(id int PRIMARY KEY, p int REFERENCES p ON DELETE {action}); CREATE TABLE g(id int PRIMARY KEY, c int REFERENCES c ON DELETE CASCADE); INSERT INTO p VALUES(1),(2); INSERT INTO c VALUES(10,1),(11,1); INSERT INTO g VALUES(100,10)"));
            db.create_branch("feat", "main").unwrap();
            execute(&mut session(&db, "feat"), &format!("{on_branch}UPDATE c SET p={parent} WHERE id=10; DELETE FROM c WHERE id=11; DELETE FROM p WHERE id=1"));
            for dry_run in [true, false] {
                let report = db.apply_branch("feat", dry_run).unwrap();
                assert!(report.conflicts.is_empty(), "{action} {parent}: {:?}", report.conflicts);
                assert_eq!((report.updated, report.deleted), (1, 2), "{action} {parent}");
            }
            assert_eq!(rows(&mut main, "SELECT id, p FROM c"), vec![vec![Datum::Int4(10), Datum::Int4(parent)]], "{action}");
            assert_eq!(rows(&mut main, "SELECT c FROM g"), vec![vec![Datum::Int4(10)]], "{action}");
        }
    }
}

#[test]
fn a_delete_waits_until_the_rows_leaving_its_cascade_have_moved() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY, u int UNIQUE); \
        CREATE TABLE child(id int PRIMARY KEY, t_id int REFERENCES t ON DELETE CASCADE); \
        INSERT INTO t VALUES (1, 1), (2, 2); INSERT INTO child VALUES (1, 1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM t WHERE id = 2; INSERT INTO t VALUES (3, 2); \
        UPDATE child SET t_id = 3; DELETE FROM t WHERE id = 1");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!((report.inserted, report.updated, report.deleted), (1, 1, 2));
    assert_eq!(rows(&mut main, "SELECT id, u FROM t"), vec![vec![Datum::Int4(3), Datum::Int4(2)]]);
    assert_eq!(rows(&mut main, "SELECT t_id FROM child"), vec![vec![Datum::Int4(3)]]);
}

#[test]
fn a_delete_that_rewrites_a_waiting_row_stays_held() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(a int, b int, u int UNIQUE, PRIMARY KEY (a, b)); \
        CREATE TABLE child(id int PRIMARY KEY, a int, b int, FOREIGN KEY (a, b) REFERENCES t ON DELETE SET NULL); \
        INSERT INTO t VALUES (1, 10, 1), (2, 20, 2); INSERT INTO child VALUES (1, 1, 10)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM t WHERE a = 2; INSERT INTO t VALUES (3, 10, 2); \
        UPDATE child SET a = 3; DELETE FROM t WHERE a = 1");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!((report.inserted, report.updated, report.deleted), (1, 1, 2));
    assert_eq!(rows(&mut main, "SELECT a, b FROM child"), vec![vec![Datum::Int4(3), Datum::Int4(10)]]);
}

#[test]
fn oid_alias_values_keep_their_oid_when_the_parent_renames_the_object() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE src(a int); CREATE TYPE e AS ENUM ('x'); CREATE TYPE c AS (r regclass, n int); \
        CREATE TABLE t(id int PRIMARY KEY, r regclass, a regclass[], c c, y regtype); \
        INSERT INTO t(id, r) VALUES (1, NULL)");
    let stored = "SELECT r::oid, a[1]::oid, (c).r::oid, y::oid FROM t ORDER BY id";
    db.create_branch("feat", "main").unwrap();
    let mut feat = session(&db, "feat");
    execute(&mut feat, "UPDATE t SET r = 'src'; \
        INSERT INTO t VALUES (2, 'src', ARRAY['src']::regclass[], ROW('src', 1), 'e')");
    let expected = rows(&mut feat, stored);
    execute(&mut main, "ALTER TABLE src RENAME TO old; CREATE TABLE src(a int); \
        ALTER TYPE e RENAME TO f; CREATE TYPE e AS ENUM ('x')");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, stored), expected);
}

#[test]
fn deletes_run_before_the_set_default_of_each_other_rewrites_their_keys() {
    // The second case holds the deletes back behind an insert that needs one of them.
    for on_branch in ["", "; INSERT INTO a_parent VALUES (3, 10)"] {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
        let mut main = session(&db, "main");
        execute(&mut main, "CREATE TABLE a_parent(id int PRIMARY KEY, u int UNIQUE); \
            CREATE TABLE b_child(id int DEFAULT 2 PRIMARY KEY REFERENCES a_parent ON DELETE SET DEFAULT); \
            INSERT INTO a_parent VALUES (1, 10), (2, 20); INSERT INTO b_child VALUES (1)");
        db.create_branch("feat", "main").unwrap();
        execute(&mut session(&db, "feat"), &format!("DELETE FROM b_child WHERE id = 1; DELETE FROM a_parent WHERE id = 1{on_branch}"));
        for dry_run in [true, false] {
            let report = db.apply_branch("feat", dry_run).unwrap();
            assert!(report.conflicts.is_empty(), "{on_branch}: {:?}", report.conflicts);
            assert_eq!(report.deleted, 2, "{on_branch}");
        }
        assert!(rows(&mut main, "SELECT id FROM b_child").is_empty(), "{on_branch}");
        let parents = rows(&mut main, "SELECT id FROM a_parent ORDER BY id");
        assert_eq!(parents[0], vec![Datum::Int4(2)], "{on_branch}");
        assert_eq!(parents.len(), if on_branch.is_empty() { 1 } else { 2 }, "{on_branch}");
    }
}

#[test]
fn apply_runs_as_the_bootstrap_superuser_under_any_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE admin SUPERUSER LOGIN; CREATE TABLE t(id int PRIMARY KEY); ALTER TABLE t OWNER TO admin");
    let options = SessionOptions { user: "admin".into(), ..SessionOptions::default() };
    let mut admin = db.session("main", options.clone()).unwrap();
    drop(main);
    execute(&mut admin, "ALTER ROLE postgres RENAME TO boss");
    db.create_branch("feat", "main").unwrap();
    execute(&mut db.session("feat", options.clone()).unwrap(), "INSERT INTO t VALUES(1)");
    // The parent renames it again, so the two branches know it under different names.
    execute(&mut admin, "ALTER ROLE boss RENAME TO chief");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut admin, "SELECT id FROM t"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn a_changed_primary_key_is_an_update_when_replacing_the_row_would_fire_its_cascade() {
    // The second case also moves a row onto the primary key that another row gave up.
    for (on_branch, expected) in [
        ("UPDATE p SET id = 10 WHERE id = 1", vec![(2, 200), (10, 100)]),
        ("DELETE FROM p WHERE id = 2; UPDATE p SET id = 2 WHERE id = 1", vec![(2, 100)]),
    ] {
        for action in ["CASCADE", "SET NULL"] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
            let mut main = session(&db, "main");
            execute(&mut main, &format!("CREATE TABLE p(id int PRIMARY KEY, code int UNIQUE); \
                CREATE TABLE c(id int PRIMARY KEY, code int REFERENCES p(code) ON DELETE {action}); \
                INSERT INTO p VALUES (1, 100), (2, 200); INSERT INTO c VALUES (1, 100)"));
            db.create_branch("feat", "main").unwrap();
            execute(&mut session(&db, "feat"), on_branch);
            for dry_run in [true, false] {
                let report = db.apply_branch("feat", dry_run).unwrap();
                assert!(report.conflicts.is_empty(), "{action} {on_branch}: {:?}", report.conflicts);
            }
            let expected: Vec<_> = expected.iter().map(|&(id, code)| vec![Datum::Int4(id), Datum::Int4(code)]).collect();
            assert_eq!(rows(&mut main, "SELECT id, code FROM p ORDER BY id"), expected, "{action}");
            assert_eq!(rows(&mut main, "SELECT code FROM c"), vec![vec![Datum::Int4(100)]], "{action}");
        }
    }
}

#[test]
fn cascade_triggers_during_replay_leave_sequences_alone() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE SEQUENCE s START 100; CREATE TABLE t(id int PRIMARY KEY); \
        CREATE TABLE child(id int PRIMARY KEY, t_id int REFERENCES t ON DELETE CASCADE); INSERT INTO t VALUES (1)");
    execute(&mut main, "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS \
        $$BEGIN PERFORM nextval('public.s'); RETURN OLD; END$$");
    execute(&mut main, "CREATE TRIGGER bump AFTER DELETE ON child FOR EACH ROW EXECUTE FUNCTION bump()");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "DELETE FROM t WHERE id = 1");
    execute(&mut main, "INSERT INTO child VALUES (1, 1)");
    for dry_run in [true, false] {
        let report = db.apply_branch("feat", dry_run).unwrap();
        assert!(!report.applied);
        assert!(!report.conflicts.is_empty());
        assert_eq!(rows(&mut main, "SELECT last_value, is_called FROM s"), vec![vec![Datum::Int8(100), Datum::Bool(false)]]);
        assert_eq!(rows(&mut main, "SELECT count(*) FROM child"), vec![vec![Datum::Int8(1)]]);
    }
}

#[test]
fn a_column_altered_to_its_own_type_on_the_branch_does_not_stop_apply() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t(k int PRIMARY KEY, a int); INSERT INTO t VALUES (1,1)");
    db.create_branch("feat", "main").unwrap();
    execute(&mut session(&db, "feat"), "ALTER TABLE t ALTER a TYPE int; UPDATE t SET a=2");
    let report = db.apply_branch("feat", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(rows(&mut main, "SELECT a FROM t"), vec![vec![Datum::Int4(2)]]);
}
