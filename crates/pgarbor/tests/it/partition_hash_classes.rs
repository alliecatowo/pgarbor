//! Hash partitions by the operator classes of users. Values from PostgreSQL 18.6 (its own test `hash_part`).
use crate::support;
use pgarbor::{Database, Datum, Session};
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

fn classes(s: &mut Session) {
    execute(s, "CREATE FUNCTION hash_noop(value int4, seed int8) RETURNS int8 LANGUAGE sql STRICT IMMUTABLE AS 'SELECT value + seed'");
    execute(s, "CREATE OPERATOR CLASS noop_ops FOR TYPE int4 USING hash AS OPERATOR 1 =, FUNCTION 2 hash_noop(int4, int8)");
    execute(
        s,
        "CREATE FUNCTION hash_length(value text, seed int8) RETURNS int8 LANGUAGE sql STRICT IMMUTABLE \
         AS $$SELECT length(coalesce(value, ''))::int8$$",
    );
    execute(s, "CREATE OPERATOR CLASS length_ops FOR TYPE text USING hash AS OPERATOR 1 =, FUNCTION 2 hash_length(text, int8)");
}

#[test]
fn a_users_hash_function_decides_the_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    classes(s);
    execute(s, "CREATE TABLE h (a int, b text, c int) PARTITION BY HASH (a noop_ops, b length_ops)");
    execute(s, "CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 4, REMAINDER 0)");
    let yes = |s: &mut Session, args: &str| rows(s, &format!("SELECT satisfies_hash_partition('h'::regclass, {args})"))[0][0] == Datum::Bool(true);
    assert!(!yes(s, "4, 0, 0, ''::text"));
    assert!(yes(s, "4, 0, 2, ''::text"));
    assert!(!yes(s, "NULL, 0, NULL"));
    assert!(!yes(s, "4, 0, VARIADIC NULL::int[]"));
    execute(s, "INSERT INTO h VALUES (2, '', 1)");
    assert_eq!(rows(s, "SELECT c FROM h0 WHERE a = 2 AND b = ''").len(), 1);
    assert_eq!(rows(s, "SELECT c FROM h WHERE a = 2 AND b = ''").len(), 1);
    fails(s, "INSERT INTO h VALUES (0, '', 1)", "23514", "no partition of relation \"h\" found for row");
}

#[test]
fn satisfies_hash_partition_checks_its_arguments() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    classes(s);
    execute(s, "CREATE TABLE plain (a int)");
    execute(s, "CREATE TABLE h (a int, b text, c int) PARTITION BY HASH (a noop_ops, b length_ops)");
    let mut refused = |args: &str, code: &str, message: &str| fails(s, &format!("SELECT satisfies_hash_partition({args})"), code, message);
    refused("0, 4, 0, NULL", "XX000", "could not open relation with OID 0");
    refused("'plain'::regclass, 4, 0, NULL", "22023", "\"plain\" is not a hash partitioned table");
    refused("'h'::regclass, 0, 0, NULL", "22023", "modulus for hash partition must be an integer value greater than zero");
    refused("'h'::regclass, 1, 1, NULL", "22023", "remainder for hash partition must be less than modulus");
    refused(
        "'h'::regclass, 3, 1, NULL::int",
        "22023",
        "number of partitioning columns (2) does not match number of partition keys provided (1)",
    );
    refused(
        "'h'::regclass, 2, 1, NULL::int, NULL::int",
        "22023",
        "column 2 of the partition key has type text, but supplied value is of type integer",
    );
    refused(
        "'h'::regclass, 2, 1, VARIADIC ARRAY[1, 2]::int[]",
        "22023",
        "column 2 of the partition key has type \"text\", but supplied value is of type \"integer\"",
    );
}

#[test]
fn a_class_without_an_extended_hash_function_has_no_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE FUNCTION plain_hash(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1'");
    execute(s, "CREATE OPERATOR CLASS plain_ops FOR TYPE int4 USING hash AS OPERATOR 1 =, FUNCTION 1 plain_hash(int)");
    execute(s, "CREATE TABLE t (a int) PARTITION BY HASH (a plain_ops)");
    let message = "operator class \"plain_ops\" of access method hash is missing support function 2 for type integer";
    fails(s, "INSERT INTO t VALUES (1)", "42P17", message);
    fails(s, "CREATE TABLE t1 PARTITION OF t FOR VALUES WITH (MODULUS 2, REMAINDER 0)", "42P17", message);
}
