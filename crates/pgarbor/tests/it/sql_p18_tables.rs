//! Table DDL behaviour from PostgreSQL 18.6's own regression files.
use crate::support;
use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

#[test]
fn typed_table_keeps_the_columns_of_its_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE person_type AS (id int, name text)");
    execute(s, "CREATE TABLE persons OF person_type");
    fails(s, "ALTER TABLE persons ADD COLUMN c text", "42809", "cannot add column to typed table");
    fails(s, "ALTER TABLE persons DROP COLUMN name", "42809", "cannot drop column from typed table");
    fails(s, "ALTER TABLE persons RENAME COLUMN id TO num", "42809", "cannot rename column of typed table");
    execute(s, "CREATE FUNCTION namelen(person_type) RETURNS int LANGUAGE sql AS 'SELECT length($1.name)'");
    execute(s, "INSERT INTO persons VALUES (1, 'test')");
    assert_eq!(rows(s, "SELECT namelen(persons) FROM persons").len(), 1);
}

#[test]
fn drop_if_exists_of_missing_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "DROP FUNCTION IF EXISTS f(no_such_type)");
    execute(s, "DROP CAST IF EXISTS (no_such_schema.t AS int)");
    execute(s, "DROP GROUP IF EXISTS no_such_role");
    execute(s, "DROP TEXT SEARCH PARSER IF EXISTS no_such_schema.p");
    fails(s, "DROP TEXT SEARCH TEMPLATE t", "42704", "text search template \"t\" does not exist");
    fails(
        s,
        "DROP OPERATOR CLASS IF EXISTS c USING no_such_am",
        "42704",
        "access method \"no_such_am\" does not exist",
    );
}
