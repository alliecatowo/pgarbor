//! Partition pruning, partitionwise aggregation and the statements around them, with PostgreSQL 18's values.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

/// The rows of the last statement, columns joined by `|`, or the error.
fn run(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    let outputs = s.simple_query(sql).map_err(|e| format!("{} {}", e.sqlstate.code(), e.message))?;
    Ok(match outputs.into_iter().last().map(|o| o.result) {
        Some(StatementResult::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(|d| d.as_str().map_or_else(|| format!("{d:?}"), str::to_string)).collect::<Vec<_>>().join("|"))
            .collect(),
        _ => Vec::new(),
    })
}

fn ok(s: &mut Session, sql: &str) -> Vec<String> {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn any_of_no_values_reads_no_partition() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE l (k int) PARTITION BY LIST (k); CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1)");
    ok(&mut s, "CREATE TABLE l2 PARTITION OF l FOR VALUES IN (2)");
    let none = ["Result", "  One-Time Filter: false"];
    assert_eq!(ok(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l WHERE k = ANY ('{}'::int[])"), none);
    assert_eq!(ok(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM l WHERE k = ALL ('{}'::int[])").len(), 5);
}

#[test]
fn a_range_key_with_many_bounds_on_each_column_is_pruned_within_a_budget() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE m (a int, b int, c int) PARTITION BY RANGE (a, b, c)");
    ok(&mut s, "CREATE TABLE ma PARTITION OF m FOR VALUES FROM (0, 0, 0) TO (50, 0, 0)");
    ok(&mut s, "CREATE TABLE mb PARTITION OF m FOR VALUES FROM (50, 0, 0) TO (200, 0, 0)");
    ok(&mut s, "INSERT INTO m VALUES (1, 1, 1), (100, 100, 100)");
    let bounds: Vec<String> = (0..80).flat_map(|i| ["a", "b"].map(|c| format!("{c} >= {i}"))).collect();
    let sql = format!("SELECT a::text FROM m WHERE {} AND c >= 0", bounds.join(" AND "));
    assert_eq!(ok(&mut s, &sql), ["100"]);
}

#[test]
fn groups_of_a_nondeterministic_column_span_partitions_of_another_collation() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    ok(&mut s, "CREATE TABLE pa (a text COLLATE ci) PARTITION BY LIST (a COLLATE \"C\")");
    ok(&mut s, "CREATE TABLE pa1 PARTITION OF pa FOR VALUES IN ('a'); CREATE TABLE pa2 PARTITION OF pa FOR VALUES IN ('A')");
    ok(&mut s, "INSERT INTO pa VALUES ('a'), ('A'), ('a'); SET enable_partitionwise_aggregate = on");
    assert_eq!(ok(&mut s, "SELECT count(*)::text, lower(a) FROM pa GROUP BY a"), ["3|a"]);
}

#[test]
fn update_does_not_list_partitions_that_a_sub_query_only_reads() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    for t in ["src", "tgt"] {
        ok(&mut s, &format!("CREATE TABLE {t} (a int) PARTITION BY RANGE (a)"));
        ok(&mut s, &format!("CREATE TABLE {t}1 PARTITION OF {t} FOR VALUES FROM (0) TO (10)"));
    }
    let plan = ok(&mut s, "EXPLAIN (COSTS OFF) UPDATE tgt SET a = s.a FROM (SELECT a FROM src LIMIT 1) s");
    assert_eq!(plan[..2], ["Update on tgt", "  Update on tgt1 tgt_1"]);
    assert!(!plan.iter().any(|line| line.contains("Update on src")), "{plan:?}");
}

#[test]
fn a_column_named_merge_and_a_type_named_generated_are_no_keywords() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE j1 (id int); CREATE TABLE j2 (id int); CREATE TABLE j3 (id int, merge int)");
    ok(&mut s, "INSERT INTO j1 VALUES (1); INSERT INTO j2 VALUES (1); INSERT INTO j3 VALUES (1, 7)");
    let joined = "SELECT merge::text FROM j3 JOIN j1 USING (id) JOIN j2 ON j3.id = j2.id";
    assert_eq!(ok(&mut s, joined), ["7"]);
    ok(&mut s, "CREATE DOMAIN generated AS int; CREATE DOMAIN d AS generated; CREATE DOMAIN d2 generated NOT NULL");
    let domains = "SELECT typname::text, typnotnull::text, typbasetype::regtype::text FROM pg_type \
                   WHERE typname IN ('d', 'd2') ORDER BY typname";
    assert_eq!(ok(&mut s, domains), ["d|false|generated", "d2|true|generated"]);
}

#[test]
fn rule_names_fold_and_drop_routine_keeps_its_tag() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE t (a int); CREATE TABLE log (a int)");
    ok(&mut s, "CREATE RULE my_rule AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a)");
    ok(&mut s, "ALTER TABLE t DISABLE RULE MY_RULE");
    assert_eq!(ok(&mut s, "SELECT ev_enabled::text FROM pg_rewrite WHERE rulename = 'my_rule'"), ["D"]);
    let quoted = run(&mut s, "ALTER TABLE t ENABLE RULE \"MY_RULE\"");
    assert_eq!(quoted, Err("42704 rule \"MY_RULE\" for relation \"t\" does not exist".to_string()));
    let out = s.simple_query("DROP ROUTINE IF EXISTS nope(nosuchtype)").expect("drop");
    assert_eq!(out[0].result, StatementResult::Command { tag: "DROP ROUTINE".to_string() });
}

#[test]
fn copy_without_a_column_list_needs_no_privilege_on_generated_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE ROLE writer; CREATE TABLE gc (a int, b int GENERATED ALWAYS AS (a + 1) STORED)");
    ok(&mut s, "ALTER TABLE gc ENABLE ROW LEVEL SECURITY; GRANT INSERT (a) ON gc TO writer; SET ROLE writer");
    let refused = "0A000 COPY FROM not supported with row-level security";
    assert_eq!(run(&mut s, "COPY gc FROM STDIN"), Err(refused.to_string()));
}

#[test]
fn a_rule_computes_new_values_again_for_each_reference() {
    // PG puts the assigned expression in the place of each NEW reference, also inside generated columns.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE SEQUENCE s; CREATE TABLE t (x bigint, y bigint GENERATED ALWAYS AS (x + 1) STORED)");
    ok(&mut s, "CREATE TABLE log (x bigint, y bigint); INSERT INTO t (x) VALUES (0)");
    ok(&mut s, "CREATE RULE r AS ON UPDATE TO t DO ALSO INSERT INTO log VALUES (new.x, new.y)");
    ok(&mut s, "UPDATE t SET x = nextval('s')");
    assert_eq!(ok(&mut s, "SELECT x::text, y::text FROM log"), ["1|3"]);
}

#[test]
fn hash_partitions_of_large_and_mixed_moduli_are_pruned() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE hp (a int) PARTITION BY HASH (a)");
    for (name, modulus, remainder) in [("hp0", 2, 0), ("hp1", 100_000_000, 1), ("hp3", 100_000_000, 3)] {
        ok(&mut s, &format!("CREATE TABLE {name} PARTITION OF hp FOR VALUES WITH (MODULUS {modulus}, REMAINDER {remainder})"));
    }
    ok(&mut s, "INSERT INTO hp SELECT g FROM generate_series(1, 20) g WHERE satisfies_hash_partition('hp'::regclass, 2, 0, g)");
    let plan = |s: &mut Session, filter: &str| ok(s, &format!("EXPLAIN (COSTS OFF) SELECT * FROM hp {filter}"));
    assert_eq!(plan(&mut s, ""), ["Append", "  ->  Seq Scan on hp0 hp_1", "  ->  Seq Scan on hp1 hp_2", "  ->  Seq Scan on hp3 hp_3"]);
    for (filter, shown) in [
        ("a = 2", "(a = 2)"),
        ("a = 2 OR a = 4", "((a = 2) OR (a = 4))"),
        ("a IS NULL", "(a IS NULL)"),
        ("a = ANY (ARRAY[1, 2, 3, 4, 5])", "(a = ANY ('{1,2,3,4,5}'::integer[]))"),
        ("a = 2 AND a > 0", "((a > 0) AND (a = 2))"),
    ] {
        assert_eq!(plan(&mut s, &format!("WHERE {filter}")), ["Seq Scan on hp0 hp".to_string(), format!("  Filter: {shown}")]);
    }
    assert_eq!(plan(&mut s, "WHERE a = 1 AND a = 2"), ["Result", "  One-Time Filter: false"]);
    assert_eq!(ok(&mut s, "SELECT (count(*) || ' ' || sum(a))::text FROM hp"), ["8 93"]);
}
