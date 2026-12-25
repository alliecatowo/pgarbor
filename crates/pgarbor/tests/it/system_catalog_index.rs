//! System catalogs are read through their indexes. Expected plans are those of PostgreSQL 18.6.

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect("query");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    rows.iter().map(|r| match &r[0] { Datum::Text(t) => t.to_string(), other => format!("{other:?}") }).collect()
}

#[test]
fn catalog_queries_use_the_system_indexes() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM pg_proc WHERE proname ~ '^(abc)$'");
    assert_eq!(
        plan,
        [
            "Index Scan using pg_proc_proname_args_nsp_index on pg_proc",
            "  Index Cond: (proname = 'abc'::text)",
            "  Filter: (proname ~ '^(abc)$'::text)",
        ]
    );
    let plan = lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT proname, proargtypes, pronamespace FROM pg_proc \
         WHERE (proname, pronamespace) > ('abs', 0) ORDER BY proname, proargtypes, pronamespace LIMIT 1",
    );
    assert_eq!(
        plan,
        [
            "Limit",
            "  ->  Index Only Scan using pg_proc_proname_args_nsp_index on pg_proc",
            "        Index Cond: (ROW(proname, pronamespace) > ROW('abs'::name, '0'::oid))",
        ]
    );
    // The rows of an index scan are those of the catalog as the transaction sees it.
    s.simple_query("BEGIN; CREATE TABLE made_here (a int, b int)").expect("setup");
    let columns = lines(&mut s, "SELECT attname FROM pg_attribute WHERE attrelid = 'made_here'::regclass AND attnum > 0");
    assert_eq!(columns.len(), 2);
    s.simple_query("ROLLBACK").expect("rollback");
    assert!(lines(&mut s, "SELECT relname FROM pg_class WHERE relname = 'made_here'").is_empty());
}

/// PUBLIC may read `pg_proc`, so its statistics serve every role.
#[test]
fn a_plain_role_gets_the_same_catalog_plan() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let sql = "EXPLAIN SELECT * FROM pg_proc WHERE proname = 'int4' AND proargnames < '{b}'";
    let superuser = lines(&mut s, sql);
    s.simple_query("CREATE ROLE plain; SET ROLE plain").expect("setup");
    assert_eq!(lines(&mut s, sql), superuser);
}

/// A locked row of `pg_class` is known by its `oid`, so no index-only scan answers it.
#[test]
fn rows_of_pg_class_are_locked_through_an_index_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t5 (a int)").expect("setup");
    for (lock, name) in [("FOR UPDATE", "pg_type"), ("FOR SHARE", "t5")] {
        let sql = format!("SELECT relname::text FROM pg_class WHERE relname = '{name}' {lock}");
        assert_eq!(lines(&mut s, &sql), [name]);
        assert_eq!(
            lines(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}")),
            [
                "LockRows".to_string(),
                "  ->  Index Scan using pg_class_relname_nsp_index on pg_class".to_string(),
                format!("        Index Cond: (relname = '{name}'::name)"),
            ]
        );
    }
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT oid FROM pg_class WHERE oid = 1259 FOR UPDATE"),
        ["LockRows", "  ->  Index Scan using pg_class_oid_index on pg_class", "        Index Cond: (oid = '1259'::oid)"]
    );
    s.simple_query("CREATE ROLE plain; SET ROLE plain").expect("role");
    let refused = s.simple_query("SELECT relname FROM pg_class WHERE relname = 't5' FOR UPDATE").expect_err("no privilege");
    assert_eq!(refused.to_string(), "ERROR: permission denied for table pg_class (42501)");
}

/// Catalogs joined to a few rows are searched by the values of those rows, through their indexes.
#[test]
fn joined_catalogs_are_searched_by_the_values_of_outer_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let plan = lines(
        &mut s,
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) \
         SELECT typ.typname, cls.relkind, proc.proname FROM pg_type typ LEFT JOIN pg_class cls ON cls.oid = typ.typrelid \
         LEFT JOIN pg_proc proc ON proc.oid = typ.typreceive WHERE typ.typname IN ('int4', 'pg_class')",
    );
    assert_eq!(
        plan,
        [
            "Nested Loop Left Join (actual rows=2.00 loops=1)",
            "  ->  Nested Loop Left Join (actual rows=2.00 loops=1)",
            "        ->  Bitmap Heap Scan on pg_type typ (actual rows=2.00 loops=1)",
            "              Recheck Cond: (typname = ANY ('{int4,pg_class}'::name[]))",
            "              ->  Bitmap Index Scan on pg_type_typname_nsp_index (actual rows=2.00 loops=1)",
            "                    Index Cond: (typname = ANY ('{int4,pg_class}'::name[]))",
            "        ->  Index Scan using pg_class_oid_index on pg_class cls (actual rows=0.50 loops=2)",
            "              Index Cond: (oid = typ.typrelid)",
            "  ->  Index Scan using pg_proc_oid_index on pg_proc proc (actual rows=1.00 loops=2)",
            "        Index Cond: (oid = (typ.typreceive)::oid)",
        ]
    );
    let plan = lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT c.relname, a.attname FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid \
         WHERE c.relname = 'pg_class' AND a.attnum > 0",
    );
    assert_eq!(
        plan,
        [
            "Nested Loop",
            "  ->  Index Scan using pg_class_relname_nsp_index on pg_class c",
            "        Index Cond: (relname = 'pg_class'::name)",
            "  ->  Index Scan using pg_attribute_relid_attnum_index on pg_attribute a",
            "        Index Cond: ((attrelid = c.oid) AND (attnum > 0))",
        ]
    );
}

/// Zero is the domain of every table constraint, whichever way the rows are found. The counts are
/// PostgreSQL 18.6's.
#[test]
fn constraints_of_no_domain_are_found_by_every_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE DOMAIN d AS int CONSTRAINT dc CHECK (value > 0); CREATE TABLE k (a int PRIMARY KEY, b d CHECK (b > 1))")
        .expect("setup");
    for settings in ["SET enable_indexscan = on", "SET enable_indexscan = off; SET enable_bitmapscan = off"] {
        s.simple_query(settings).expect("settings");
        for zero in ["0", "'0'::oid", "0::int8"] {
            assert_eq!(lines(&mut s, &format!("SELECT count(*)::text FROM pg_constraint WHERE contypid = {zero}")), ["195"]);
        }
        let domain = "SELECT conname::text FROM pg_constraint WHERE contypid = 'd'::regtype";
        assert_eq!(lines(&mut s, domain), ["dc"]);
    }
}

/// A key of `DISTINCT` that the input computes itself has no parentheses around it (PostgreSQL 18.7).
#[test]
fn a_distinct_key_is_shown_as_the_input_computes_it() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET enable_sort = off").expect("set");
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT (i || '/' || j)::pg_lsn FROM generate_series(1, 3) i, generate_series(1, 3) j");
    assert_eq!(plan[1], "  Group Key: ((((i.i)::text || '/'::text) || (j.j)::text))::pg_lsn");
}

/// The sort that a parallel `DISTINCT` puts above its hash table gets the key passed up (PostgreSQL 18.7).
#[test]
fn a_parallel_distinct_sorts_a_computed_key_in_parentheses() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for sql in [
        "CREATE TABLE k (a int)",
        "INSERT INTO k SELECT g FROM generate_series(1, 100000) g",
        "ANALYZE k",
        "CREATE FUNCTION same(a int) RETURNS int LANGUAGE plpgsql PARALLEL SAFE AS 'BEGIN RETURN a; END'",
        "SET parallel_setup_cost = 0",
        "SET parallel_tuple_cost = 0",
        "SET min_parallel_table_scan_size = 0",
    ] {
        s.simple_query(sql).expect("setup");
    }
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT same(a % 5) FROM k");
    let keys: Vec<&str> = plan.iter().filter(|l| l.contains("Sort Key")).map(|l| l.trim()).collect();
    assert_eq!(keys, ["Sort Key: (same((a % 5)))"], "{plan:?}");
}
