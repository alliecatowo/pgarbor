//! PG 18 `NOT NULL ... NOT VALID` table constraints. Expected behaviour taken from PostgreSQL 18.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn not_valid_not_null_is_enforced_for_new_rows_until_validated() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int)");
    execute(&mut s, "INSERT INTO t VALUES (NULL)");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT n NOT NULL x NOT VALID");
    let state = "SELECT convalidated FROM pg_constraint WHERE conname = 'n'";
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(false)]]);
    assert!(s.simple_query("INSERT INTO t VALUES (NULL)").is_err());
    assert!(s.simple_query("ALTER TABLE t ADD PRIMARY KEY (x)").is_err());
    assert!(s.simple_query("ALTER TABLE t VALIDATE CONSTRAINT n").is_err());
    execute(&mut s, "DELETE FROM t");
    execute(&mut s, "ALTER TABLE t ALTER x SET NOT NULL");
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, "CREATE TABLE u (a int, NOT NULL a NOT VALID)");
}

#[test]
fn a_partitioned_table_answers_null_tests_from_its_own_constraint() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "create table ntp (a int, b int) partition by list (b)",
        "create table ntc partition of ntp for values in (1)",
        "insert into ntp values (null, 1), (2, 1)",
        "alter table ntc add constraint ntc_nn not null a not valid",
        "alter table ntp alter column a set not null",
    ] {
        crate::support::execute(&mut s, sql);
    }
    for (sql, rows) in [
        ("select count(*) from ntp where a is null", "0"),
        ("select count(*) from ntc where a is null", "1"),
        ("select count(*) from ntp where a is not null", "2"),
        ("select count(*) from (values (1)) v(x) left join ntp on ntp.b = v.x where ntp.a is null", "1"),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn on_conflict_reads_a_constant_array_to_prove_an_index_predicate() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(&mut s, "create table oca (a int, b int)");
    crate::support::execute(&mut s, "create unique index on oca (a) where b > 0");
    for predicate in ["b in (1, null)", "b = any('{1,2}')", "b = any('{}'::int[])"] {
        crate::support::execute(&mut s, &format!("insert into oca values (1, 1) on conflict (a) where {predicate} do nothing"));
    }
    assert_eq!(
        crate::support::seen(&mut s, "insert into oca values (1, 1) on conflict (a) where b in (1, -1) do nothing"),
        "42P10 there is no unique or exclusion constraint matching the ON CONFLICT specification"
    );
}

#[test]
fn a_duplicate_key_is_reported_before_a_null_in_a_table_not_rewritten() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    crate::support::execute(&mut s, "create table dup_null (a int, b int)");
    crate::support::execute(&mut s, "insert into dup_null values (null, 1), (1, 1), (1, 2)");
    for (sql, error) in [
        ("alter table dup_null add primary key (a)", "23505 could not create unique index \"dup_null_pkey\""),
        ("alter table dup_null add check (b > 1), add unique (a)", "23505 could not create unique index \"dup_null_a_key\""),
        ("alter table dup_null alter a type bigint, add primary key (a)", "23502 column \"a\" of relation \"dup_null\" contains null values"),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), error, "{sql}");
    }
}
