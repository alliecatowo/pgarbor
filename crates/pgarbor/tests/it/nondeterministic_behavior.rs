//! What a nondeterministic collation reaches beyond plain comparisons: routines, partitioning, keys, grouping.
//! Expected values are those of PostgreSQL 18.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const CI: &str = "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)";

#[test]
fn routines_compare_with_the_collation_of_their_call() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, CI);
    execute(&mut s, "CREATE FUNCTION eq_sql(text, text) RETURNS boolean LANGUAGE sql AS 'SELECT $1 = $2'");
    execute(&mut s, "CREATE FUNCTION eq_pl(x text, y text) RETURNS boolean LANGUAGE plpgsql AS \
        'declare xx text := x; begin return xx = y; end'");
    execute(&mut s, "CREATE FUNCTION eq_own(x text, y text) RETURNS boolean LANGUAGE plpgsql AS \
        'declare xx text COLLATE \"POSIX\" := x; begin return xx = y; end'");
    let yes = Datum::Bool(true);
    assert_eq!(
        rows(&mut s, "SELECT eq_sql('a' COLLATE ci, 'A'), eq_pl('a' COLLATE ci, 'A')"),
        vec![vec![yes.clone(), yes]]
    );
    let err = s.simple_query("SELECT eq_own('a', 'a' COLLATE \"C\")").unwrap_err();
    assert_eq!(err.message, "could not determine which collation to use for string comparison");
}

#[test]
fn equal_strings_stay_together_in_partitions_keys_and_groups() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, CI);
    execute(&mut s, "CREATE TABLE p (b text COLLATE ci) PARTITION BY HASH (b)");
    execute(&mut s, "CREATE TABLE p0 PARTITION OF p FOR VALUES WITH (MODULUS 2, REMAINDER 0)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES WITH (MODULUS 2, REMAINDER 1)");
    execute(&mut s, "INSERT INTO p VALUES ('def'), ('DEF')");
    assert_eq!(
        rows(&mut s, "SELECT (SELECT count(*) FROM p0) <> (SELECT count(*) FROM p1)"),
        vec![vec![Datum::Bool(true)]]
    );
    execute(&mut s, "CREATE TABLE pk (x text COLLATE ci PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE fk (x text COLLATE ci REFERENCES pk)");
    execute(&mut s, "INSERT INTO pk VALUES ('abc')");
    execute(&mut s, "INSERT INTO fk VALUES ('ABC')");
    let err = s.simple_query("CREATE TABLE bad (x text COLLATE \"C\" REFERENCES pk)").unwrap_err();
    assert_eq!(err.sqlstate.0, *b"42P21");
    // The condition reads the group, not the rows under it.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM p GROUP BY b HAVING b = 'def' COLLATE \"C\" OR b = 'DEF' COLLATE \"C\""),
        vec![vec![Datum::Int8(2)]]
    );
}
