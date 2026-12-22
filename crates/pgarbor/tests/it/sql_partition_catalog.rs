//! What the catalog says about partitioned tables and indexes. Every expected row was read from
//! PostgreSQL 18.6 over the same statements.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The one text column of `sql`'s rows; the queries join their columns with `concat_ws`.
fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.to_string(),
            other => panic!("expected one text column, got {other:?}"),
        })
        .collect()
}

fn setup(statements: &[&str]) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in statements {
        execute(&mut s, sql);
    }
    (db, s)
}

const TABLES: &[&str] = &[
    "CREATE TABLE r(a int NOT NULL, b text, c numeric) PARTITION BY RANGE (a, b)",
    "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1, 'a') TO (10, 'm')",
    "CREATE TABLE rd PARTITION OF r DEFAULT",
    "CREATE TABLE l(a int, b text, PRIMARY KEY (b)) PARTITION BY LIST (b)",
    "CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('x', 'y')",
    "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('z') PARTITION BY HASH (b)",
    "CREATE TABLE l2a PARTITION OF l2 FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
    "CREATE INDEX r_a ON r(a)",
    "CREATE INDEX r_only ON ONLY r(c)",
];

#[test]
fn pg_class_flags_of_partitioned_tables_and_indexes() {
    let (_db, mut s) = setup(TABLES);
    let got = lines(
        &mut s,
        "SELECT concat_ws('|', relname, relkind, relfilenode = 0, relpages, reltuples, relhasindex, relhassubclass,
                          relispartition, pg_get_expr(relpartbound, oid))
         FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind IN ('r', 'p', 'i', 'I') ORDER BY relname",
    );
    assert_eq!(
        got,
        [
            "l|p|t|0|-1|t|t|f",
            "l1|r|f|0|-1|t|f|t|FOR VALUES IN ('x', 'y')",
            "l1_pkey|i|f|1|0|f|f|t",
            "l2|p|t|0|-1|t|t|t|FOR VALUES IN ('z')",
            "l2_pkey|I|t|0|0|f|t|t",
            "l2a|r|f|0|-1|t|f|t|FOR VALUES WITH (modulus 2, remainder 0)",
            "l2a_pkey|i|f|1|0|f|f|t",
            "l_pkey|I|t|0|0|f|t|f",
            "r|p|t|0|-1|t|t|f",
            "r1|r|f|0|-1|t|f|t|FOR VALUES FROM (1, 'a') TO (10, 'm')",
            "r1_a_idx|i|f|1|0|f|f|t",
            "r_a|I|t|0|0|f|t|f",
            "r_only|I|t|0|0|f|f|f",
            "rd|r|f|0|-1|t|f|t|DEFAULT",
            "rd_a_idx|i|f|1|0|f|f|t",
        ]
    );
}

#[test]
fn partition_functions_walk_indexes() {
    let (_db, mut s) = setup(TABLES);
    // No ORDER BY: the function returns a parent's partitions in OID order.
    let tree = "SELECT concat_ws('|', relid::regclass, coalesce(parentrelid::regclass::text, '-'), isleaf, level)
                FROM pg_partition_tree('REL')";
    assert_eq!(lines(&mut s, &tree.replace("REL", "l_pkey")), [
        "l_pkey|-|f|0",
        "l1_pkey|l_pkey|t|1",
        "l2_pkey|l_pkey|f|1",
        "l2a_pkey|l2_pkey|t|2",
    ]);
    assert_eq!(lines(&mut s, &tree.replace("REL", "l2_pkey")), ["l2_pkey|l_pkey|f|0", "l2a_pkey|l2_pkey|t|1"]);
    assert_eq!(lines(&mut s, &tree.replace("REL", "r_only")), ["r_only|-|f|0"]);
    assert_eq!(
        lines(&mut s, "SELECT relid::regclass::text FROM pg_partition_ancestors('l2a_pkey')"),
        ["l2a_pkey", "l2_pkey", "l_pkey"]
    );
    assert_eq!(lines(&mut s, "SELECT pg_partition_root('l2a_pkey')::text"), ["l_pkey"]);
    execute(&mut s, "CREATE TABLE plain(a int PRIMARY KEY)");
    assert!(lines(&mut s, &tree.replace("REL", "plain_pkey")).is_empty());
}

#[test]
fn partition_tree_lists_siblings_by_oid_not_by_bound() {
    let (_db, mut s) = setup(&[
        "CREATE TABLE p(a int) PARTITION BY RANGE (a)",
        "CREATE TABLE p_high PARTITION OF p FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE p_low PARTITION OF p FOR VALUES FROM (0) TO (10)",
    ]);
    assert_eq!(
        lines(&mut s, "SELECT relid::regclass::text FROM pg_partition_tree('p')"),
        ["p", "p_high", "p_low"]
    );
}
