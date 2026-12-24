//! Foreign keys that reference a partitioned table, and the partitions below it. A foreign key depends on
//! every partition its rows can point into, so dropping such a partition is refused under RESTRICT and
//! takes the foreign key along under CASCADE. The DML and maintenance checks at the end are refused as
//! PostgreSQL 18.7 refuses them. Messages, details, hints and SQLSTATEs are PostgreSQL 18.7's.

use crate::support;

use pgarbor::{Database, PgError, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

const RESTRICT_HINT: &str = "Use DROP ... CASCADE to drop the dependent objects too.";

/// A database with `pk` partitioned into `pk1` (0-10) and `pk2` (10-20), `rf` referencing `pk`, and one
/// referencing row in each partition.
fn fixture() -> (tempfile::TempDir, Database, Session) {
    let setup = [
        "CREATE TABLE pk(id int PRIMARY KEY) PARTITION BY RANGE (id)",
        "CREATE TABLE pk1 PARTITION OF pk FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE pk2 PARTITION OF pk FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE rf(id int PRIMARY KEY, pid int REFERENCES pk)",
        "INSERT INTO pk VALUES (1), (11)",
        "INSERT INTO rf VALUES (1, 1), (2, 11)",
    ];
    fixture_with(&setup)
}

fn fixture_with(setup: &[&str]) -> (tempfile::TempDir, Database, Session) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let db = Database::create(dir.path().join("t.pgarbor"), Default::default()).expect("new database");
    let mut s = session(&db, "main");
    setup.iter().for_each(|sql| execute(&mut s, sql));
    (dir, db, s)
}

/// The SQLSTATE, message, detail and hint of a statement that must fail.
fn refused(s: &mut Session, sql: &str) -> (String, String, Option<String>, Option<String>) {
    match s.simple_query(sql) {
        Ok(_) => panic!("{sql} must be refused"),
        Err(e) => {
            let PgError { sqlstate, message, detail, hint, .. } = e;
            (sqlstate.code().to_string(), message, detail, hint)
        }
    }
}

/// The (message, detail) of every notice `sql` raises.
fn notices(s: &mut Session, sql: &str) -> Vec<(String, Option<String>)> {
    let output = s.simple_query(sql).unwrap_or_else(|e| panic!("SQL {sql:?} failed: {e:?}"));
    output.iter().flat_map(|o| o.notices.iter()).map(|n| (n.message.clone(), n.detail.clone())).collect()
}

fn count(s: &mut Session, sql: &str) -> i64 {
    match rows(s, sql).as_slice() {
        [row] => match row.as_slice() {
            [Datum::Int8(n)] => *n,
            other => panic!("one count expected for {sql}: {other:?}"),
        },
        other => panic!("one count expected for {sql}: {other:?}"),
    }
}

fn relation_exists(s: &mut Session, name: &str) -> bool {
    count(s, &format!("SELECT count(*) FROM pg_class WHERE relname = '{name}'")) == 1
}

fn foreign_key_exists(s: &mut Session, name: &str) -> bool {
    count(s, &format!("SELECT count(*) FROM pg_constraint WHERE conname = '{name}' AND contype = 'f'")) == 1
}

fn refused_restrict(message: &str, detail: &str) -> (String, String, Option<String>, Option<String>) {
    ("2BP01".to_string(), message.to_string(), Some(detail.to_string()), Some(RESTRICT_HINT.to_string()))
}

fn cascade_notice(constraint: &str) -> (String, Option<String>) {
    (format!("drop cascades to constraint {constraint} on table rf"), None)
}

#[test]
fn dropping_a_referenced_leaf_partition_is_refused_and_changes_nothing() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(
        refused(&mut s, "DROP TABLE pk2"),
        refused_restrict("cannot drop table pk2 because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table pk2"),
    );
    assert!(relation_exists(&mut s, "pk2"));
    assert!(foreign_key_exists(&mut s, "rf_pid_fkey"));
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn cascade_drops_the_foreign_key_with_a_notice_and_keeps_the_referencing_rows() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(notices(&mut s, "DROP TABLE pk2 CASCADE"), vec![cascade_notice("rf_pid_fkey")]);
    assert!(!relation_exists(&mut s, "pk2"));
    assert!(!foreign_key_exists(&mut s, "rf_pid_fkey"));
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn partitioned_partitions_at_several_levels_are_refused_by_their_own_name() {
    let (_dir, _db, mut s) = fixture_with(&[
        "CREATE TABLE pk(id int PRIMARY KEY) PARTITION BY RANGE (id)",
        "CREATE TABLE mid PARTITION OF pk FOR VALUES FROM (0) TO (20) PARTITION BY RANGE (id)",
        "CREATE TABLE leaf1 PARTITION OF mid FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE leaf2 PARTITION OF mid FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE rf(id int PRIMARY KEY, pid int REFERENCES pk)",
    ]);
    assert_eq!(
        refused(&mut s, "DROP TABLE leaf1"),
        refused_restrict("cannot drop table leaf1 because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table leaf1"),
    );
    assert_eq!(
        refused(&mut s, "DROP TABLE mid"),
        refused_restrict("cannot drop table mid because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table mid"),
    );
    assert_eq!(notices(&mut s, "DROP TABLE mid CASCADE"), vec![cascade_notice("rf_pid_fkey")]);
    assert!(!relation_exists(&mut s, "leaf2"));
    assert!(!foreign_key_exists(&mut s, "rf_pid_fkey"));
}

#[test]
fn several_targets_are_refused_with_the_generic_title_and_the_first_partition_found() {
    let generic = "cannot drop desired object(s) because other objects depend on them";
    let (_dir, _db, mut s) = fixture();
    let refused_with = |detail: &str| ("2BP01".to_string(), generic.to_string(), Some(detail.to_string()), Some(RESTRICT_HINT.to_string()));
    assert_eq!(refused(&mut s, "DROP TABLE pk1, pk2"), refused_with("constraint rf_pid_fkey on table rf depends on table pk1"));
    assert_eq!(refused(&mut s, "DROP TABLE pk2, pk"), refused_with("constraint rf_pid_fkey on table rf depends on table pk2"));
    assert_eq!(refused(&mut s, "DROP TABLE pk, pk2"), refused_with("constraint rf_pid_fkey on table rf depends on table pk"));
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
    assert!(relation_exists(&mut s, "pk2"));
}

#[test]
fn referencing_table_in_the_same_command_drops_with_the_partition() {
    let (_dir, _db, mut s) = fixture();
    execute(&mut s, "DROP TABLE pk2, rf");
    assert!(!relation_exists(&mut s, "pk2"));
    assert!(!relation_exists(&mut s, "rf"));
    assert!(!foreign_key_exists(&mut s, "rf_pid_fkey"));
}

#[test]
fn referenced_root_stays_refused_as_before() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(
        refused(&mut s, "DROP TABLE pk"),
        refused_restrict("cannot drop table pk because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table pk"),
    );
    assert_eq!(
        refused(&mut s, "DROP TABLE pk, pk1, pk2"),
        (
            "2BP01".to_string(),
            "cannot drop desired object(s) because other objects depend on them".to_string(),
            Some("constraint rf_pid_fkey on table rf depends on table pk".to_string()),
            Some(RESTRICT_HINT.to_string()),
        ),
    );
    assert_eq!(notices(&mut s, "DROP TABLE pk CASCADE"), vec![cascade_notice("rf_pid_fkey")]);
    assert!(!relation_exists(&mut s, "pk1"));
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn detached_partition_drops_freely() {
    let (_dir, _db, mut s) = fixture();
    execute(&mut s, "DELETE FROM rf WHERE pid = 11");
    execute(&mut s, "ALTER TABLE pk DETACH PARTITION pk2");
    execute(&mut s, "DROP TABLE pk2");
    assert!(!relation_exists(&mut s, "pk2"));
    assert!(foreign_key_exists(&mut s, "rf_pid_fkey"));
}

#[test]
fn attached_partition_is_refused_like_the_others() {
    let (_dir, _db, mut s) = fixture();
    execute(&mut s, "CREATE TABLE pk5(id int PRIMARY KEY)");
    execute(&mut s, "ALTER TABLE pk ATTACH PARTITION pk5 FOR VALUES FROM (30) TO (40)");
    assert_eq!(
        refused(&mut s, "DROP TABLE pk5"),
        refused_restrict("cannot drop table pk5 because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table pk5"),
    );
    assert!(relation_exists(&mut s, "pk5"));
}

#[test]
fn self_referencing_partitioned_table_is_refused_and_cascades() {
    let (_dir, _db, mut s) = fixture_with(&[
        "CREATE TABLE sp(id int PRIMARY KEY, pid int REFERENCES sp) PARTITION BY RANGE (id)",
        "CREATE TABLE sp1 PARTITION OF sp FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE sp2 PARTITION OF sp FOR VALUES FROM (10) TO (20)",
    ]);
    assert_eq!(
        refused(&mut s, "DROP TABLE sp1"),
        refused_restrict("cannot drop table sp1 because other objects depend on it", "constraint sp_pid_fkey on table sp depends on table sp1"),
    );
    assert_eq!(notices(&mut s, "DROP TABLE sp2 CASCADE"), vec![("drop cascades to constraint sp_pid_fkey on table sp".to_string(), None)]);
    assert!(!foreign_key_exists(&mut s, "sp_pid_fkey"));
}

#[test]
fn dropping_a_schema_with_a_referenced_partition_is_refused_and_cascades() {
    let (_dir, _db, mut s) = fixture_with(&[
        "CREATE TABLE pk(id int PRIMARY KEY) PARTITION BY RANGE (id)",
        "CREATE TABLE rf(id int PRIMARY KEY, pid int REFERENCES pk)",
        "CREATE SCHEMA s8",
        "CREATE TABLE s8.pk3 PARTITION OF pk FOR VALUES FROM (20) TO (30)",
    ]);
    assert_eq!(
        refused(&mut s, "DROP SCHEMA s8"),
        (
            "2BP01".to_string(),
            "cannot drop schema s8 because other objects depend on it".to_string(),
            Some("table s8.pk3 depends on schema s8\nconstraint rf_pid_fkey on table rf depends on table s8.pk3".to_string()),
            Some(RESTRICT_HINT.to_string()),
        ),
    );
    assert_eq!(
        notices(&mut s, "DROP SCHEMA s8 CASCADE"),
        vec![(
            "drop cascades to 2 other objects".to_string(),
            Some("drop cascades to table s8.pk3\ndrop cascades to constraint rf_pid_fkey on table rf".to_string()),
        )],
    );
    assert!(!foreign_key_exists(&mut s, "rf_pid_fkey"));
}

#[test]
fn drop_owned_refuses_an_owned_partition_and_cascade_takes_the_foreign_key() {
    let (_dir, _db, mut s) = fixture();
    execute(&mut s, "CREATE ROLE fk_owner_part");
    execute(&mut s, "ALTER TABLE pk2 OWNER TO fk_owner_part");
    assert_eq!(
        refused(&mut s, "DROP OWNED BY fk_owner_part"),
        refused_restrict("cannot drop table pk2 because other objects depend on it", "constraint rf_pid_fkey on table rf depends on table pk2"),
    );
    assert_eq!(notices(&mut s, "DROP OWNED BY fk_owner_part CASCADE"), vec![cascade_notice("rf_pid_fkey")]);
    assert!(!relation_exists(&mut s, "pk2"));
    assert!(!foreign_key_exists(&mut s, "rf_pid_fkey"));
}

#[test]
fn on_commit_drop_partition_takes_the_foreign_key_quietly() {
    let (_dir, _db, mut s) = fixture_with(&[]);
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TEMP TABLE tpk(id int PRIMARY KEY) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TEMP TABLE tp1 PARTITION OF tpk FOR VALUES FROM (0) TO (10) ON COMMIT DROP");
    execute(&mut s, "CREATE TEMP TABLE trf(id int PRIMARY KEY, pid int REFERENCES tpk)");
    execute(&mut s, "COMMIT");
    assert!(!relation_exists(&mut s, "tp1"));
    assert!(relation_exists(&mut s, "trf"));
    assert!(relation_exists(&mut s, "tpk"));
    assert!(!foreign_key_exists(&mut s, "trf_pid_fkey"));
}

#[test]
fn on_commit_drop_of_the_referencing_table_and_its_partition_drops_both() {
    let (_dir, _db, mut s) = fixture_with(&[]);
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TEMP TABLE tpk(id int PRIMARY KEY) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TEMP TABLE tp1 PARTITION OF tpk FOR VALUES FROM (0) TO (10) ON COMMIT DROP");
    execute(&mut s, "CREATE TEMP TABLE trf(id int PRIMARY KEY, pid int REFERENCES tpk) ON COMMIT DROP");
    execute(&mut s, "COMMIT");
    assert!(!relation_exists(&mut s, "tp1"));
    assert!(!relation_exists(&mut s, "trf"));
    assert!(relation_exists(&mut s, "tpk"));
}

#[test]
fn on_commit_drop_of_a_partition_is_no_error_while_the_referencing_table_stays() {
    let (_dir, _db, mut s) = fixture_with(&[]);
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TEMP TABLE tpk(id int PRIMARY KEY) PARTITION BY RANGE (id)");
    execute(&mut s, "CREATE TEMP TABLE tp1 PARTITION OF tpk FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "CREATE TEMP TABLE trf(id int PRIMARY KEY, pid int REFERENCES tpk) ON COMMIT DROP");
    execute(&mut s, "COMMIT");
    assert!(relation_exists(&mut s, "tp1"));
    assert!(relation_exists(&mut s, "tpk"));
    assert!(!relation_exists(&mut s, "trf"));
}

#[test]
fn truncate_of_a_referenced_partition_is_refused() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(
        refused(&mut s, "TRUNCATE pk2"),
        (
            "0A000".to_string(),
            "cannot truncate a table referenced in a foreign key constraint".to_string(),
            Some("Table \"rf\" references \"pk2\".".to_string()),
            Some("Truncate table \"rf\" at the same time, or use TRUNCATE ... CASCADE.".to_string()),
        ),
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn detach_with_referencing_rows_is_refused_also_concurrently() {
    let (_dir, _db, mut s) = fixture();
    let refused_detach = (
        "23503".to_string(),
        "removing partition \"pk1\" violates foreign key constraint \"rf_pid_fkey_1\"".to_string(),
        Some("Key (pid)=(1) is still referenced from table \"rf\".".to_string()),
        None,
    );
    assert_eq!(refused(&mut s, "ALTER TABLE pk DETACH PARTITION pk1"), refused_detach);
    assert_eq!(refused(&mut s, "ALTER TABLE pk DETACH PARTITION pk1 CONCURRENTLY"), refused_detach);
    assert!(relation_exists(&mut s, "pk1"));
}

#[test]
fn delete_of_a_referenced_row_in_a_partition_is_refused() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(
        refused(&mut s, "DELETE FROM pk WHERE id = 1"),
        (
            "23503".to_string(),
            "update or delete on table \"pk1\" violates foreign key constraint \"rf_pid_fkey_1\" on table \"rf\"".to_string(),
            Some("Key (id)=(1) is still referenced from table \"rf\".".to_string()),
            None,
        ),
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn update_that_moves_a_referenced_row_to_another_partition_is_refused() {
    let (_dir, _db, mut s) = fixture();
    assert_eq!(
        refused(&mut s, "UPDATE pk SET id = 5 WHERE id = 11"),
        (
            "23503".to_string(),
            "update or delete on table \"pk\" violates foreign key constraint \"rf_pid_fkey\" on table \"rf\"".to_string(),
            Some("Key (id)=(11) is still referenced from table \"rf\".".to_string()),
            None,
        ),
    );
    assert_eq!(
        refused(&mut s, "UPDATE pk SET id = 12 WHERE id = 11"),
        (
            "23503".to_string(),
            "update or delete on table \"pk2\" violates foreign key constraint \"rf_pid_fkey_2\" on table \"rf\"".to_string(),
            Some("Key (id)=(11) is still referenced from table \"rf\".".to_string()),
            None,
        ),
    );
    assert_eq!(count(&mut s, "SELECT count(*) FROM rf"), 2);
}

#[test]
fn drop_owned_takes_the_newest_object_first() {
    let setup = [
        "CREATE ROLE owner_a",
        "CREATE TABLE pk(id int PRIMARY KEY) PARTITION BY RANGE (id)",
        "CREATE TABLE pk2 PARTITION OF pk FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (id)",
        "CREATE TABLE pk21 PARTITION OF pk2 FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE e(id int PRIMARY KEY)",
        "CREATE TABLE d(id int PRIMARY KEY)",
        "ALTER TABLE pk2 OWNER TO owner_a",
        "ALTER TABLE pk21 OWNER TO owner_a",
        "ALTER TABLE e OWNER TO owner_a",
        "ALTER TABLE d OWNER TO owner_a",
        "CREATE TABLE rf(x int CONSTRAINT fk REFERENCES pk, y int CONSTRAINT fke REFERENCES e, \
         z int CONSTRAINT fkd REFERENCES d)",
    ];
    let (_dir, _db, mut s) = fixture_with(&setup);
    // PostgreSQL 18.7 takes the targets newest first and reports them in the reverse of that order.
    let detail = "constraint fk on table rf depends on table pk21\n\
                  constraint fke on table rf depends on table e\n\
                  constraint fkd on table rf depends on table d";
    let want = refused_restrict("cannot drop desired object(s) because other objects depend on them", detail);
    assert_eq!(refused(&mut s, "DROP OWNED BY owner_a"), want);
}
