//! Custom operator class partition bound validation (`CREATE TABLE ... PARTITION OF` and
//! `ALTER TABLE ... ATTACH PARTITION`).
//!
//! Standalone test file; register in `crates/pgarbor/tests/it/main.rs` as:
//! `mod wave3_partition_complete;`

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_common::PgError;
use pgarbor_types::Datum;

fn error(s: &mut Session, sql: &str) -> PgError {
    s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: expected error"))
}

#[test]
fn create_table_partition_of_with_custom_opclass() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION my_int4_sort(int4, int4) RETURNS int LANGUAGE sql \
         AS $$ SELECT CASE WHEN $1 = $2 THEN 0 WHEN $1 > $2 THEN 1 ELSE -1 END; $$",
    );
    execute(
        &mut s,
        "CREATE OPERATOR CLASS test_int4_ops FOR TYPE int4 USING btree AS \
         OPERATOR 1 < (int4, int4), OPERATOR 2 <= (int4, int4), \
         OPERATOR 3 = (int4, int4), OPERATOR 4 >= (int4, int4), \
         OPERATOR 5 > (int4, int4), FUNCTION 1 my_int4_sort(int4, int4)",
    );
    execute(&mut s, "CREATE TABLE partkey_t (a int4) PARTITION BY RANGE (a test_int4_ops)");
    execute(&mut s, "CREATE TABLE partkey_t_1 PARTITION OF partkey_t FOR VALUES FROM (0) TO (1000)");
    execute(&mut s, "INSERT INTO partkey_t VALUES (100)");
    execute(&mut s, "INSERT INTO partkey_t VALUES (200)");
    assert_eq!(
        rows(&mut s, "SELECT a FROM partkey_t_1 ORDER BY a"),
        [[Datum::Int4(100)], [Datum::Int4(200)]]
    );
    let err = error(
        &mut s,
        "CREATE TABLE partkey_t_overlap PARTITION OF partkey_t FOR VALUES FROM (500) TO (1500)",
    );
    assert!(err.message.contains("would overlap"), "unexpected error: {}", err.message);
}

#[test]
fn attach_partition_with_custom_opclass() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION at_test_sql_partop(int4, int4) RETURNS int LANGUAGE sql \
         AS $$ SELECT CASE WHEN $1 = $2 THEN 0 WHEN $1 > $2 THEN 1 ELSE -1 END; $$",
    );
    execute(
        &mut s,
        "CREATE OPERATOR CLASS at_test_sql_partop FOR TYPE int4 USING btree AS \
         OPERATOR 1 < (int4, int4), OPERATOR 2 <= (int4, int4), \
         OPERATOR 3 = (int4, int4), OPERATOR 4 >= (int4, int4), \
         OPERATOR 5 > (int4, int4), FUNCTION 1 at_test_sql_partop(int4, int4)",
    );
    execute(&mut s, "CREATE TABLE at_test_sql_partop (a int) PARTITION BY RANGE (a at_test_sql_partop)");
    execute(&mut s, "CREATE TABLE at_test_sql_partop_1 (a int)");
    execute(
        &mut s,
        "ALTER TABLE at_test_sql_partop ATTACH PARTITION at_test_sql_partop_1 FOR VALUES FROM (0) TO (10)",
    );
    execute(&mut s, "INSERT INTO at_test_sql_partop VALUES (5)");
    assert_eq!(rows(&mut s, "SELECT a FROM at_test_sql_partop_1"), [[Datum::Int4(5)]]);
}

#[test]
fn reverse_order_opclass_validates_bounds_using_support_proc() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION rev_int4_cmp(int4, int4) RETURNS int LANGUAGE sql \
         AS $$ SELECT CASE WHEN $1 = $2 THEN 0 WHEN $1 < $2 THEN 1 ELSE -1 END; $$",
    );
    execute(
        &mut s,
        "CREATE OPERATOR CLASS rev_int4_ops FOR TYPE int4 USING btree AS \
         OPERATOR 1 > (int4, int4), OPERATOR 2 >= (int4, int4), \
         OPERATOR 3 = (int4, int4), OPERATOR 4 <= (int4, int4), \
         OPERATOR 5 < (int4, int4), FUNCTION 1 rev_int4_cmp(int4, int4)",
    );
    execute(&mut s, "CREATE TABLE rev_p (a int4) PARTITION BY RANGE (a rev_int4_ops)");
    let err = error(
        &mut s,
        "CREATE TABLE rev_bad PARTITION OF rev_p FOR VALUES FROM (0) TO (10)",
    );
    assert!(err.message.contains("empty range bound"), "unexpected error: {}", err.message);
    execute(&mut s, "CREATE TABLE rev_p1 PARTITION OF rev_p FOR VALUES FROM (10) TO (0)");
    execute(&mut s, "CREATE TABLE rev_p2 (a int4)");
    let err = error(
        &mut s,
        "ALTER TABLE rev_p ATTACH PARTITION rev_p2 FOR VALUES FROM (5) TO (-5)",
    );
    assert!(err.message.contains("would overlap"), "unexpected error: {}", err.message);
    execute(&mut s, "ALTER TABLE rev_p ATTACH PARTITION rev_p2 FOR VALUES FROM (0) TO (-10)");
    execute(&mut s, "INSERT INTO rev_p VALUES (5), (-5)");
    assert_eq!(rows(&mut s, "SELECT a FROM rev_p1"), [[Datum::Int4(5)]]);
    assert_eq!(rows(&mut s, "SELECT a FROM rev_p2"), [[Datum::Int4(-5)]]);
}
