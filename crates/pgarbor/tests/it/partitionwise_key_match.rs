//! Which join conditions match a partition key for partitionwise join (plan shapes from PostgreSQL 18.7).
use pgarbor::Database;

use crate::support::{execute, rows, session};

#[test]
fn joins_on_text_keys_are_done_partition_by_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    for (table, key, low, high) in [
        ("p", "c", "1", "2"),
        ("e", "ltrim(c, 'A')", "1", "2"),
        ("x", "(c || 'x')", "1x", "2x"),
        ("k", "(c COLLATE \"C\")", "1", "2"),
    ] {
        execute(s, &format!("CREATE TABLE {table} (c text) PARTITION BY LIST ({key})"));
        execute(s, &format!("CREATE TABLE {table}1 PARTITION OF {table} FOR VALUES IN ('{low}')"));
        execute(s, &format!("CREATE TABLE {table}2 PARTITION OF {table} FOR VALUES IN ('{high}')"));
    }
    // A column with a collation of its own, which no `COLLATE` in the query names.
    execute(s, "CREATE TABLE d (c text COLLATE \"C\") PARTITION BY LIST (c)");
    execute(s, "CREATE TABLE d1 PARTITION OF d FOR VALUES IN ('1')");
    execute(s, "CREATE TABLE d2 PARTITION OF d FOR VALUES IN ('2')");
    execute(s, "SET enable_partitionwise_join = on");
    for (from, on, apart) in [
        ("p a, p b", "a.c = b.c", true),
        ("p a, e b", "a.c = ltrim(b.c, 'A')", true),
        ("e a, e b", "ltrim(a.c, 'A') = ltrim(b.c, 'A')", true),
        ("x a, x b", "a.c || 'x' = b.c || 'x'", true),
        ("k a, k b", "a.c = b.c COLLATE \"C\"", true),
        ("d a, d b", "a.c = b.c", true),
        // Another collation than the key's.
        ("k a, k b", "a.c = b.c", false),
        ("p a, p b", "a.c = b.c COLLATE \"C\"", false),
    ] {
        let plan = rows(s, &format!("EXPLAIN (COSTS OFF) SELECT * FROM {from} WHERE {on}"));
        let top = format!("{:?}", plan.first());
        assert_eq!(top.contains("Append"), apart, "{on}: {plan:?}");
    }
}
