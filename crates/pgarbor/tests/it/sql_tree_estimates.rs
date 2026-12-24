//! Row estimates over inheritance trees, expression statistics and coerced arrays, as PostgreSQL 18 shows them.
use crate::support;
use pgarbor::{Database, OpenOptions, Session};
use support::*;

/// The estimated rows of the top plan node.
fn estimate(s: &mut Session, sql: &str) -> String {
    let line = format!("{:?}", rows(s, &format!("EXPLAIN {sql}"))[0]);
    line.split("rows=").nth(1).and_then(|r| r.split(' ').next()).unwrap_or_default().to_string()
}

#[test]
fn grouping_a_tree_uses_the_statistics_of_the_whole_tree() {
    let dir = std::env::temp_dir().join(format!("pgarbor-tree-estimates-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::create(&dir.join("db.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p(a int, b int)",
        "CREATE TABLE c() INHERITS (p)",
        "INSERT INTO p SELECT mod(a,50), mod(a,100) FROM generate_series(0, 1999) a",
        "INSERT INTO c SELECT mod(a,100), mod(a,100) FROM generate_series(0, 999) a",
        "CREATE STATISTICS pst ON a, b FROM p",
        "ANALYZE p",
        "ANALYZE c",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(estimate(&mut s, "SELECT a, b FROM p* GROUP BY 1, 2"), "150");
    let plan = format!("{:?}", rows(&mut s, "EXPLAIN SELECT * FROM p WHERE a = ANY('{1,2}'::int[]::numeric[])"));
    assert!(plan.contains("'{1,2}'::numeric[]") && !plan.contains("integer[]"), "{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_on_a_partitioned_table_reads_no_row() {
    let dir = std::env::temp_dir().join(format!("pgarbor-only-partitioned-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::create(&dir.join("db.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE q(i int, a int) PARTITION BY RANGE (i)");
    execute(&mut s, "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (1) TO (10)");
    execute(&mut s, "INSERT INTO q VALUES (1, 1)");
    let plan = format!("{:?}", rows(&mut s, "EXPLAIN SELECT a FROM ONLY q GROUP BY 1"));
    assert!(plan.contains("One-Time Filter: false"), "{plan}");
    assert_eq!(estimate(&mut s, "SELECT a FROM ONLY q GROUP BY 1"), "1");
    assert!(rows(&mut s, "SELECT * FROM ONLY q").is_empty());
    drop(s);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn numeric_histograms_and_null_array_elements_are_counted_as_postgresql_does() {
    let dir = std::env::temp_dir().join(format!("pgarbor-numeric-estimates-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::create(&dir.join("db.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE n(c numeric)");
    execute(&mut s, "INSERT INTO n SELECT i FROM generate_series(1,1000) i");
    execute(&mut s, "ANALYZE n");
    assert_eq!(estimate(&mut s, "SELECT * FROM n WHERE c < 100"), "99");
    assert_eq!(estimate(&mut s, "SELECT * FROM n WHERE c = ANY(ARRAY[1,null,2])"), "2");
    assert_eq!(estimate(&mut s, "SELECT * FROM n WHERE c <= ANY(ARRAY[null,100]::numeric[])"), "100");
    drop(s);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_constant_among_the_elements_of_a_column_is_estimated_by_element_frequencies() {
    let dir = std::env::temp_dir().join(format!("pgarbor-element-estimates-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::create(&dir.join("db.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(ia int[])");
    execute(&mut s, "INSERT INTO m SELECT array[mod(i,25)] FROM generate_series(1,5000) i");
    execute(&mut s, "ANALYZE m");
    assert_eq!(estimate(&mut s, "SELECT * FROM m WHERE 4 = ANY(ia)"), "200");
    assert_eq!(estimate(&mut s, "SELECT * FROM m WHERE 4 <> ALL(ia)"), "4800");
    drop(s);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hash_keys_counted_together_make_hash_join_buckets_small() {
    let dir = std::env::temp_dir().join(format!("pgarbor-joint-bucket-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::create(&dir.join("db.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE sb_1 AS SELECT gs % 10 AS x, gs % 10 AS y, gs % 10 AS z FROM generate_series(1, 1e4) AS gs",
        "CREATE TABLE sb_2 AS SELECT gs % 49 AS x, gs % 51 AS y, gs % 73 AS z, 'abc' || gs AS payload FROM generate_series(1, 1e4) AS gs",
        "CREATE STATISTICS extstat_sb_2 (ndistinct) ON x, y, z FROM sb_2",
        "ANALYZE sb_1, sb_2",
    ] {
        execute(&mut s, sql);
    }
    let plan = format!("{:?}", rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM sb_1 a, sb_2 b WHERE a.x = b.x AND a.y = b.y AND a.z = b.z"));
    assert!(plan.contains("Hash Join") && !plan.contains("Merge Join"), "{plan}");
    drop(s);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
