use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn array_slice_update_takes_array_rhs() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int[])");
    execute(&mut s, "INSERT INTO t VALUES (ARRAY[1,2,3])");
    execute(&mut s, "UPDATE t SET a[1:2] = ARRAY[7,8]");
    assert_eq!(rows(&mut s, "SELECT a::text FROM t"), vec![vec![Datum::Text("{7,8,3}".into())]]);
}

#[test]
fn verbose_maintenance_distinguishes_database_and_skipped_targets() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE leaf PARTITION OF p FOR VALUES FROM (0) TO (10)");
    let notices = |s: &mut pgarbor::Session, sql: &str| {
        let output = s.simple_query(sql).expect(sql);
        output.into_iter().flat_map(|o| o.notices).map(|n| n.message.clone()).collect::<Vec<_>>()
    };
    assert!(notices(&mut s, "VACUUM (VERBOSE)").contains(&"vacuuming \"postgres.public.t\"".into()));
    assert!(notices(&mut s, "ANALYZE (VERBOSE)").contains(&"analyzing \"public.t\"".into()));
    let both = notices(&mut s, "VACUUM (ANALYZE, VERBOSE) t");
    let phases: Vec<_> = both.iter().filter(|m| m.starts_with("vacuuming") || m.starts_with("analyzing")).collect();
    assert_eq!(phases, [r#"vacuuming "postgres.public.t""#, r#"analyzing "public.t""#]);
    let all = notices(&mut s, "VACUUM (ANALYZE, VERBOSE)");
    assert!(all.contains(&r#"vacuuming "postgres.public.t""#.into()));
    assert!(all.contains(&r#"analyzing "public.t""#.into()));
    assert_eq!(notices(&mut s, "VACUUM (VERBOSE) ONLY p"), vec!["VACUUM ONLY of partitioned table \"p\" has no effect"]);
    assert!(notices(&mut s, "VACUUM (VERBOSE, ONLY_DATABASE_STATS)").is_empty());
    execute(&mut s, "BEGIN");
    assert_eq!(s.simple_query("VACUUM ONLY p").expect_err("transaction restriction").sqlstate.code(), "25001");
    execute(&mut s, "ROLLBACK");
}

#[test]
fn nested_insert_rechecks_the_domain_of_the_field_container() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN positive_array AS int[] CHECK (VALUE[1]>0)");
    execute(&mut s, "CREATE TYPE composite_type AS (f positive_array)");
    execute(&mut s, "CREATE TABLE t(c composite_type)");
    assert_eq!(s.simple_query("INSERT INTO t(c.f[1]) VALUES (-1)").expect_err("domain check").sqlstate.code(), "23514");
    execute(&mut s, "INSERT INTO t(c.f[1]) VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT (c).f::text FROM t"), vec![vec![Datum::Text("{1}".into())]]);
}

#[test]
fn explicit_verbose_maintenance_announces_only_processed_relations() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY RANGE(a)");
    execute(&mut s, "CREATE TABLE leaf PARTITION OF p FOR VALUES FROM (0) TO (10)");
    let notices = s.simple_query("VACUUM (VERBOSE) p").expect("vacuum");
    let lines: Vec<_> = notices.iter().flat_map(|o| &o.notices).map(|n| n.message.as_str()).collect();
    assert!(lines.contains(&"vacuuming \"postgres.public.leaf\""));
    assert!(!lines.contains(&"vacuuming \"postgres.public.p\""));
    execute(&mut s, "CREATE ROLE visitor");
    execute(&mut s, "SET ROLE visitor");
    let notices = s.simple_query("VACUUM (VERBOSE) leaf").expect("skipped vacuum");
    assert!(!notices.iter().flat_map(|o| &o.notices).any(|n| n.message.starts_with("vacuuming")));
}

#[test]
fn regconstant_dependencies_require_existing_objects() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW v AS SELECT '4000000000'::regtype AS typ");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_depend WHERE refobjid=4000000000::oid"), vec![vec![Datum::Int8(0)]]);
    execute(&mut s, "CREATE TABLE t(a regtype DEFAULT '4000000000'::regtype)");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_depend WHERE refobjid=4000000000::oid"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn nested_insert_casts_typmodded_array_result() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE test_array_type AS (f varchar(3)[])");
    execute(&mut s, "CREATE TABLE t(c test_array_type)");
    execute(&mut s, "INSERT INTO t(c.f[1]) VALUES ('abc')");
    assert_eq!(rows(&mut s, "SELECT (c).f::text FROM t"), vec![vec![Datum::Text("{abc}".into())]]);
    assert_eq!(s.simple_query("INSERT INTO t(c.f[1]) VALUES ('abcd')").expect_err("typmod violation").sqlstate.code(), "22001");
}

#[test]
fn defaults_deduplicate_regclass_dependencies() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE seq");
    execute(&mut s, "CREATE TABLE t(a bigint DEFAULT nextval('seq'::regclass) + nextval('seq'::regclass))");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_depend WHERE refobjid='seq'::regclass AND classid='pg_attrdef'::regclass"), vec![vec![Datum::Int8(1)]]);
}
