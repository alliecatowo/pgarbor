mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn partition_keys_publish_explicit_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, r#"CREATE TABLE t(v text) PARTITION BY LIST (lower(v) COLLATE "C"); CREATE TABLE u(v text) PARTITION BY LIST (v COLLATE "C")"#);
    assert_eq!(rows(&mut s, "SELECT partattrs::text, partcollation::text, partexprs IS NULL FROM pg_partitioned_table WHERE partrelid='t'::regclass"), vec![vec![Datum::text("0"),Datum::text("950"),Datum::Bool(false)]]);
    assert_eq!(rows(&mut s, "SELECT partattrs::text, partcollation::text, partexprs IS NULL FROM pg_partitioned_table WHERE partrelid='u'::regclass"), vec![vec![Datum::text("1"),Datum::text("950"),Datum::Bool(true)]]);
}
