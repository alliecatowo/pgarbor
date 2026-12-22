//! Btree access paths beyond plain comparisons, and partial-index arbiter inference.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn null_and_prefix_conditions_return_the_filtered_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a text COLLATE \"C\", b int)");
    execute(&mut s, "INSERT INTO t VALUES ('ab', 1), ('abc', 2), ('ac', 3), (NULL, 4)");
    execute(&mut s, "CREATE INDEX ON t(a)");
    assert_eq!(rows(&mut s, "SELECT b FROM t WHERE a IS NULL"), [[Datum::Int4(4)]]);
    assert_eq!(rows(&mut s, "SELECT b FROM t WHERE a LIKE 'ab%' ORDER BY b"), [[Datum::Int4(1)], [Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "SELECT b FROM t WHERE a LIKE 'ac'"), [[Datum::Int4(3)]]);
}

#[test]
fn arbiter_predicate_need_only_imply_the_index_predicate() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX ON t(a) WHERE b > 0");
    execute(&mut s, "INSERT INTO t VALUES (1, 10)");
    execute(&mut s, "INSERT INTO t VALUES (1, 20) ON CONFLICT (a) WHERE b > 5 DO UPDATE SET b = excluded.b");
    assert_eq!(rows(&mut s, "SELECT b FROM t"), [[Datum::Int4(20)]]);
}

#[test]
fn a_user_operator_named_like_a_pattern_match_bounds_no_index_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO t VALUES ('abc'), ('xyz')");
    execute(&mut s, "CREATE INDEX ON t(a)");
    execute(&mut s, "CREATE SCHEMA own");
    execute(&mut s, "CREATE FUNCTION own.yes(text, text) RETURNS bool LANGUAGE sql IMMUTABLE AS 'select true'");
    execute(&mut s, "CREATE OPERATOR own.~ (LEFTARG = text, RIGHTARG = text, FUNCTION = own.yes)");
    execute(&mut s, "SET enable_seqscan = off");
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE a OPERATOR(own.~) '^ab'").len(), 2);
}
