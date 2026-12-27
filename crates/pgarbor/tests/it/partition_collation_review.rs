use crate::support;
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

#[test]
fn partition_key_collation_follows_the_result_of_the_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, r#"CREATE DOMAIN d AS text COLLATE "C"; CREATE TYPE ct AS (x text COLLATE "C")"#);
    // Collation OIDs: 100 default, 950 "C", 951 "POSIX", as PostgreSQL 18.6 records them.
    for (key, collation) in [
        (r#"CASE WHEN a COLLATE "C" = 'x' THEN a ELSE a END"#, "100"),
        ("CASE i WHEN 'x' THEN a ELSE a END", "100"),
        ("CASE WHEN a = 'x' THEN i ELSE a END", "951"),
        (r#"CASE WHEN true THEN a COLLATE "C" ELSE i END"#, "950"),
        ("a || (i = 'a')::text", "100"),
        ("coalesce(a, i)", "951"),
        ("i::d", "950"),
        (r#"(a COLLATE "default")::d"#, "100"),
        ("(r).x", "950"),
        ("arr[1]", "950"),
    ] {
        execute(&mut s, &format!(r#"CREATE TABLE t(a text, i text COLLATE "POSIX", r ct, arr text[] COLLATE "C") PARTITION BY RANGE (({key}))"#));
        let recorded = rows(&mut s, "SELECT partcollation::text FROM pg_partitioned_table WHERE partrelid='t'::regclass");
        assert_eq!(recorded, vec![vec![Datum::text(collation)]], "{key}");
        execute(&mut s, "DROP TABLE t");
    }
    for (key, state) in [("i || j", "42P16"), (r#"upper(i COLLATE "C") || (j COLLATE "default")"#, "42P21")] {
        let sql = format!(r#"CREATE TABLE t(i text COLLATE "POSIX", j text COLLATE "C") PARTITION BY RANGE (({key}))"#);
        let error = s.simple_query(&sql).expect_err(key);
        assert_eq!(error.sqlstate.0, state.as_bytes(), "{key}");
    }
}
