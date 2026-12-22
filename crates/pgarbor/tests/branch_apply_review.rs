mod support;

use pgarbor::{Database, OpenOptions};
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
