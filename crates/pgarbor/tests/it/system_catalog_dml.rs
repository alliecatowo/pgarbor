//! A superuser's writes to system catalogs: what they changed has the effect it has in PostgreSQL 18.7, goes
//! back with a rollback, is there after the database is opened again, and values that cannot be read back
//! are refused.

use std::sync::Arc;

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_fault::{FaultPlan, FaultVfs};
use pgarbor_types::Datum;

fn code(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

fn count(s: &mut Session, sql: &str) -> usize {
    rows(s, sql).len()
}

const VIEW_DEPENDENCY: &str = "DELETE FROM pg_depend WHERE objid = (SELECT oid FROM pg_rewrite \
    WHERE ev_class = 'v'::regclass) AND refobjsubid = 2";

#[test]
fn a_deleted_dependency_is_not_followed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int); CREATE VIEW v AS SELECT a, b FROM t");
    assert_eq!(code(&mut s, "ALTER TABLE t DROP COLUMN b"), "2BP01");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SAVEPOINT p");
    assert_eq!(count(&mut s, &format!("{VIEW_DEPENDENCY} RETURNING deptype")), 1);
    execute(&mut s, "ALTER TABLE t ALTER COLUMN b TYPE bigint");
    execute(&mut s, "ROLLBACK TO p");
    assert_eq!(code(&mut s, "ALTER TABLE t DROP COLUMN b"), "2BP01");
    execute(&mut s, "ROLLBACK");

    // An inserted row holds back a DROP like a recorded one.
    execute(&mut s, "CREATE TABLE u (x int); CREATE TABLE w (x int)");
    execute(&mut s, "INSERT INTO pg_depend VALUES ('pg_class'::regclass, 'w'::regclass, 0, \
        'pg_class'::regclass, 'u'::regclass, 0, 'n')");
    assert_eq!(code(&mut s, "DROP TABLE u"), "2BP01");
    execute(&mut s, "DELETE FROM pg_depend WHERE objid = 'w'::regclass AND refobjid = 'u'::regclass");
    execute(&mut s, "DROP TABLE u");

    let bad = "INSERT INTO pg_depend VALUES (1, 2, 0, 3, 4, 0, 'n')";
    assert_eq!(code(&mut s, bad), "0A000");
    assert_eq!(code(&mut s, "UPDATE pg_depend SET objid = NULL WHERE objid = 'w'::regclass"), "0A000");
}

#[test]
fn updated_columns_take_effect_and_bad_values_are_refused() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r; CREATE TABLE t (a int NOT NULL); CREATE TYPE e AS ENUM ('x'); \
        CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE INDEX i ON t (a)");

    execute(&mut s, "UPDATE pg_proc SET prosrc = 'SELECT 2' WHERE proname = 'f'");
    assert_eq!(rows(&mut s, "SELECT f()"), [[Datum::Int4(2)]]);
    execute(&mut s, "UPDATE pg_attribute SET attnotnull = false WHERE attrelid = 't'::regclass AND attname = 'a'");
    execute(&mut s, "INSERT INTO t VALUES (NULL)");
    execute(&mut s, "UPDATE pg_class SET relacl = '{r=r/postgres}' WHERE relname = 't'");
    execute(&mut s, "SET ROLE r");
    assert_eq!(count(&mut s, "SELECT * FROM t"), 1);
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "UPDATE pg_authid SET rolcreatedb = true WHERE rolname = 'r'");
    assert_eq!(rows(&mut s, "SELECT rolcreatedb FROM pg_roles WHERE rolname = 'r'"), [[Datum::Bool(true)]]);
    execute(&mut s, "UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'i'::regclass");
    assert_eq!(count(&mut s, "SELECT 1 FROM pg_index WHERE indexrelid = 'i'::regclass AND NOT indisvalid"), 1);

    let size = "SELECT reltuples FROM pg_class WHERE oid = 'pg_depend'::regclass";
    let before = rows(&mut s, size);
    execute(&mut s, "MERGE INTO pg_class c USING (SELECT 'pg_depend'::regclass AS oid) j ON j.oid = c.oid \
        WHEN MATCHED THEN UPDATE SET reltuples = reltuples + 1 RETURNING j.oid");
    let (Datum::Float4(old), Datum::Float4(new)) = (&before[0][0], &rows(&mut s, size)[0][0]) else {
        panic!("reltuples is real")
    };
    assert_eq!(*new, old + 1.0);

    for bad in [
        "UPDATE pg_proc SET provolatile = 'q' WHERE proname = 'f'",
        "UPDATE pg_proc SET proname = 'g' WHERE proname = 'f'",
        "UPDATE pg_proc SET procost = 2 WHERE proname = 'int4pl'",
        "UPDATE pg_class SET relowner = 1 WHERE relname = 't'",
        "UPDATE pg_class SET relhasindex = false WHERE relname = 't'",
        "DELETE FROM pg_class WHERE relname = 't'",
        "DELETE FROM pg_type WHERE typname = 'e'",
        "INSERT INTO pg_type (oid) VALUES (1)",
    ] {
        assert_eq!(code(&mut s, bad), "0A000", "{bad}");
    }
    assert_eq!(code(&mut s, "UPDATE pg_proc SET procost = NULL WHERE proname = 'f'"), "23502");
    assert_eq!(rows(&mut s, "SELECT f()"), [[Datum::Int4(2)]]);
}

#[test]
fn what_was_written_is_there_after_a_crash() {
    const PATH: &str = "/catalog_dml.pgarbor";
    let options = |vfs: &FaultVfs| OpenOptions { vfs: Some(Arc::new(vfs.clone())), ..OpenOptions::default() };
    let vfs = FaultVfs::new(FaultPlan::none(35));
    let db = Database::create(PATH, options(&vfs)).expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (a int, b int)",
        "CREATE VIEW v AS SELECT a, b FROM t",
        "CREATE TABLE gone (c int)",
        VIEW_DEPENDENCY,
        "DELETE FROM pg_class WHERE relname = 'gone'",
    ] {
        execute(&mut s, sql);
    }
    // Only what was synced is left; the database is not closed.
    let image = vfs.crash_image().expect("image");
    let after = FaultVfs::from_image(&image, FaultPlan::none(35));
    let db = Database::open(PATH, options(&after)).expect("recover");
    let mut s = session(&db, "main");
    assert_eq!(count(&mut s, "SELECT 1 FROM pg_depend WHERE refobjid = 't'::regclass AND refobjsubid = 2"), 0);
    assert_eq!(code(&mut s, "SELECT * FROM gone"), "42P01");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN b TYPE bigint");
}
