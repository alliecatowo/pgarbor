//! Tables partitioned by an older PGArbor, which placed rows in byte order also under an ICU collation
//! (amendment `catalog-partition-collation-order`). Expected rows of a new table were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_common::KvRead;
use pgarbor_core::{SessionRequest, TxnOptions};
use pgarbor_types::Datum;
use std::ops::Bound;

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

/// Remove the mark of every partition key, as a file of an older build has it.
pub(crate) fn forget_the_mark(db: &Database) -> usize {
    use pgarbor_catalog::model::{CatalogObject, ObjKind};
    use pgarbor_catalog::persist::codec::{decode_object, put_object};
    use pgarbor_catalog::persist::keys::{decode_key, CatalogKey};
    let engine = db.engine();
    let raw = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = engine.begin(&raw, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    let mut kv = txn.kv("UPDATE");
    let all: Vec<_> = kv.scan(Bound::Unbounded, Bound::Unbounded).unwrap().map(|e| e.unwrap()).collect();
    let mut marks = 0;
    for (key, value) in all {
        if let Ok(CatalogKey::Object(ObjKind::Relation, _)) = decode_key(&key) {
            if let Ok(CatalogObject::Relation(mut rel)) = decode_object(ObjKind::Relation, &key, &value) {
                if let Some(pk) = rel.partition_key.as_mut() {
                    if pk.placed_by_collation {
                        pk.placed_by_collation = false;
                        put_object(&mut kv, &CatalogObject::Relation(rel)).unwrap();
                        marks += 1;
                    }
                }
            }
        }
    }
    txn.commit().unwrap();
    marks
}

const PLACED: &str = "SELECT tableoid::regclass::text || ':' || a FROM t ORDER BY a COLLATE \"C\"";

fn create(s: &mut Session) {
    for sql in [
        "CREATE TABLE t (a text COLLATE \"en-x-icu\") PARTITION BY RANGE (a)",
        "CREATE TABLE p PARTITION OF t FOR VALUES FROM ('a') TO ('z')",
        "CREATE TABLE d PARTITION OF t DEFAULT",
        "CREATE TABLE l (a text COLLATE \"en-x-icu\") PARTITION BY LIST (a)",
        "CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('b', 'B')",
    ] {
        execute(s, sql);
    }
}

#[test]
fn a_table_of_an_older_build_keeps_byte_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        create(&mut s);
        execute(&mut s, "CREATE TABLE m (a text COLLATE \"en-x-icu\") PARTITION BY RANGE (a)");
        assert_eq!(forget_the_mark(&db), 3);
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    // The rows go where the older build put them.
    execute(&mut s, "INSERT INTO t VALUES ('a'), ('B'), ('b'), ('A')");
    assert_eq!(texts(&mut s, PLACED), ["d:A", "d:B", "p:a", "p:b"]);
    for (value, want) in [("A", "A"), ("B", "B"), ("a", "a"), ("b", "b")] {
        assert_eq!(texts(&mut s, &format!("SELECT a FROM t WHERE a = '{value}'")), [want]);
    }
    // PostgreSQL's answer for these rows: the comparison itself follows the collation.
    assert_eq!(texts(&mut s, "SELECT a FROM t WHERE a >= 'B' ORDER BY a"), ["B"]);
    assert_eq!(texts(&mut s, "SELECT a FROM t WHERE a < 'b' ORDER BY a"), ["a", "A"]);
    execute(&mut s, "UPDATE t SET a = 'c' WHERE a = 'B'");
    execute(&mut s, "UPDATE t SET a = 'C' WHERE a = 'b'");
    assert_eq!(texts(&mut s, PLACED), ["d:A", "d:C", "p:a", "p:c"]);
    assert_eq!(
        texts(&mut s, "SELECT pg_get_partition_constraintdef('p'::regclass)"),
        ["((a IS NOT NULL) AND ((a)::text >= 'a'::text COLLATE \"C\") AND ((a)::text < 'z'::text COLLATE \"C\"))"]
    );
    // New bounds are checked in the same order, against the siblings and the rows of the default partition.
    let error = s.simple_query("CREATE TABLE q PARTITION OF t FOR VALUES FROM ('A') TO ('B')").unwrap_err();
    assert_eq!(error.sqlstate.code(), "23514", "{}", error.message);
    execute(&mut s, "CREATE TABLE q PARTITION OF t FOR VALUES FROM ('D') TO ('F')");
    execute(&mut s, "INSERT INTO t VALUES ('E')");
    // Planning rules no partition out by the collation's order, by either form of a comparison.
    assert_eq!(texts(&mut s, "SELECT a FROM t WHERE a = 'E'"), ["E"]);
    assert_eq!(texts(&mut s, "SELECT a FROM t WHERE a > '9' AND a < 'd' ORDER BY a"), ["a", "A", "c", "C"]);
    assert_eq!(texts(&mut s, "SELECT a FROM t WHERE a < 'a' COLLATE \"C\" ORDER BY a"), ["A", "C", "E"]);
    execute(&mut s, "SET enable_partitionwise_aggregate = on; SET enable_partitionwise_join = on");
    assert_eq!(texts(&mut s, "SELECT a FROM t GROUP BY a ORDER BY a"), ["a", "A", "c", "C", "E"]);
    assert_eq!(texts(&mut s, "SELECT x.a FROM t x JOIN t y USING (a) ORDER BY a"), ["a", "A", "c", "C", "E"]);
    execute(&mut s, "INSERT INTO l VALUES ('b'), ('B')");
    assert_eq!(texts(&mut s, "SELECT a FROM l WHERE a = 'B'"), ["B"]);
    // A bound that is empty in the collation's order.
    execute(&mut s, "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM ('Z') TO ('a')");
    execute(&mut s, "INSERT INTO m VALUES ('_')");
    assert_eq!(texts(&mut s, "SELECT a FROM m WHERE a = '_'"), ["_"]);
    execute(&mut s, "ALTER TABLE m DETACH PARTITION m1 CONCURRENTLY");
    assert_eq!(texts(&mut s, "SELECT a FROM m1"), ["_"]);
    execute(&mut s, "ALTER TABLE m ATTACH PARTITION m1 FOR VALUES FROM ('Z') TO ('a')");
}

#[test]
fn a_new_table_places_rows_as_postgresql_does() {
    let (_db, mut s) = crate::support::open_main();
    create(&mut s);
    execute(&mut s, "INSERT INTO t VALUES ('a'), ('B'), ('b'), ('A')");
    assert_eq!(texts(&mut s, PLACED), ["p:A", "p:B", "p:a", "p:b"]);
    assert_eq!(
        texts(&mut s, "SELECT pg_get_partition_constraintdef('p'::regclass)"),
        ["((a IS NOT NULL) AND (a >= 'a'::text COLLATE \"en-x-icu\") AND (a < 'z'::text COLLATE \"en-x-icu\"))"]
    );
    let error = s.simple_query("CREATE TABLE q PARTITION OF t FOR VALUES FROM ('A') TO ('C')").unwrap_err();
    assert_eq!(error.message, "partition \"q\" would overlap partition \"p\"");
}

#[test]
fn a_table_of_an_older_build_is_not_pruned_by_the_collation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        for sql in [
            "CREATE TABLE r (a text COLLATE \"en-x-icu\") PARTITION BY RANGE (a)",
            "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM ('a') TO ('c')",
            "CREATE TABLE r2 PARTITION OF r FOR VALUES FROM ('D') TO ('F')",
        ] {
            execute(&mut s, sql);
        }
        assert_eq!(forget_the_mark(&db), 1);
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "INSERT INTO r VALUES ('a'), ('b'), ('D'), ('E')");
    // 'D' and 'E' come after 'c' in the collation and before it in bytes, where their partition was chosen.
    assert_eq!(texts(&mut s, "SELECT a FROM r WHERE a > 'c' ORDER BY a"), ["D", "E"]);
    assert_eq!(texts(&mut s, "SELECT a FROM r WHERE a < 'c' ORDER BY a"), ["a", "b"]);
    assert_eq!(texts(&mut s, "SELECT a FROM r WHERE a = 'E'"), ["E"]);
}

#[test]
fn a_table_of_an_older_build_is_not_planned_partition_by_partition() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        for sql in [
            "CREATE TABLE r (a text COLLATE \"en-x-icu\") PARTITION BY RANGE (a)",
            "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM ('a') TO ('c')",
            "CREATE TABLE r2 PARTITION OF r FOR VALUES FROM ('D') TO ('F')",
        ] {
            execute(&mut s, sql);
        }
        assert_eq!(forget_the_mark(&db), 1);
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "INSERT INTO r VALUES ('a'), ('b'), ('D'), ('E')");
    execute(&mut s, "SET enable_partitionwise_aggregate = on");
    let plan = texts(&mut s, "EXPLAIN (COSTS OFF) SELECT a, count(*) FROM r GROUP BY a");
    assert_eq!(plan.iter().filter(|line| line.contains("Aggregate")).count(), 1, "{plan:?}");
    // The same while the statement runs, when the value compared with is a parameter.
    execute(&mut s, "SET plan_cache_mode = force_generic_plan");
    execute(&mut s, "PREPARE after(text) AS SELECT a FROM r WHERE a > $1 ORDER BY a");
    assert_eq!(texts(&mut s, "EXECUTE after('c')"), ["D", "E"]);
}

#[test]
fn a_table_of_an_older_build_is_not_joined_partition_by_partition() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
        for table in ["o", "p"] {
            execute(&mut s, &format!("CREATE TABLE {table} (a text COLLATE ci) PARTITION BY RANGE (a)"));
            execute(&mut s, &format!("CREATE TABLE {table}1 PARTITION OF {table} FOR VALUES FROM ('a') TO ('c')"));
            execute(&mut s, &format!("CREATE TABLE {table}d PARTITION OF {table} DEFAULT"));
        }
        assert_eq!(forget_the_mark(&db), 2);
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    // Equal under the collation, but the older build put 'B' in od and 'b' in p1.
    execute(&mut s, "INSERT INTO o VALUES ('B')");
    execute(&mut s, "INSERT INTO p VALUES ('b')");
    execute(&mut s, "SET enable_partitionwise_join = on");
    assert_eq!(texts(&mut s, "SELECT o.a FROM o JOIN p ON o.a = p.a"), ["B"]);
}
