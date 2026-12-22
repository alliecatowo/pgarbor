//! Indexes on user operator classes: the comparison or hash function of the class decides what the
//! index finds, in which order, and what a unique index refuses.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn failure(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
    (e.sqlstate.code().to_string(), e.message)
}

/// The single text column of a query, joined by spaces.
fn column(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => {
            rows.iter().map(|r| r[0].as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join(" ")
        }
        other => panic!("expected rows: {other:?}"),
    }
}

/// `abs_ops` orders integers by their absolute value, which no key encoding knows.
const ABS_CLASS: &str = "
    CREATE FUNCTION abs_lt(int4, int4) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) < abs($2)';
    CREATE FUNCTION abs_eq(int4, int4) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) = abs($2)';
    CREATE FUNCTION abs_gt(int4, int4) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) > abs($2)';
    CREATE FUNCTION abs_cmp(int4, int4) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) - abs($2)';
    CREATE OPERATOR |<| (leftarg = int4, rightarg = int4, procedure = abs_lt, commutator = |>|);
    CREATE OPERATOR |=| (leftarg = int4, rightarg = int4, procedure = abs_eq, commutator = |=|);
    CREATE OPERATOR |>| (leftarg = int4, rightarg = int4, procedure = abs_gt, commutator = |<|);
    CREATE OPERATOR CLASS abs_ops FOR TYPE int4 USING btree AS
        OPERATOR 1 |<|, OPERATOR 3 |=|, OPERATOR 5 |>|, FUNCTION 1 abs_cmp(int4, int4);
    CREATE TABLE t (id int4, v int4);
    INSERT INTO t VALUES (1, 3), (2, -1), (3, 2), (4, -5), (5, NULL), (6, -3);";

#[test]
fn a_btree_searches_and_orders_with_the_comparison_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE INDEX t_abs ON t (v abs_ops); SET enable_seqscan = off; SET enable_bitmapscan = off");
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v |>| 2");
    assert_eq!(plan, "Index Scan using t_abs on t   Index Cond: (v |>| 2)");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |>| 2"), "1 6 4");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE 3 |=| v ORDER BY id"), "1 6");
    // The operators of the builtin class are not members of this one.
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v > 2");
    assert!(plan.starts_with("Seq Scan on t"), "{plan}");
    // Maintenance keeps the entry of the row, not of the key bytes.
    run(&mut s, "UPDATE t SET v = -9 WHERE id = 3; DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (7, 4)");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |>| 2"), "6 7 4 3");
    // Sorting by the operator can take the order from the index.
    assert_eq!(column(&mut s, "SELECT v::text AS s FROM t ORDER BY v USING |<|"), "-1 -3 4 -5 -9 NULL");
    assert_eq!(column(&mut s, "SELECT v::text AS s FROM t WHERE v IS NOT NULL ORDER BY v USING |>| LIMIT 2"), "-9 -5");
}

#[test]
fn a_unique_index_refuses_keys_the_function_calls_equal() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    let (code, message) = failure(&mut s, "CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    assert_eq!((code.as_str(), message.as_str()), ("23505", "could not create unique index \"t_abs\""));
    run(&mut s, "DELETE FROM t WHERE id = 6; CREATE UNIQUE INDEX t_abs ON t (v abs_ops)");
    let (code, message) = failure(&mut s, "INSERT INTO t VALUES (8, -2)");
    assert_eq!(code, "23505");
    assert_eq!(message, "duplicate key value violates unique constraint \"t_abs\"");
    let (code, _) = failure(&mut s, "UPDATE t SET v = 1 WHERE id = 3");
    assert_eq!(code, "23505");
    // The row's own key and a second NULL do not conflict.
    run(&mut s, "UPDATE t SET v = -2 WHERE id = 3; INSERT INTO t VALUES (9, NULL)");
    run(&mut s, "INSERT INTO t VALUES (10, -3) ON CONFLICT DO NOTHING");
    assert_eq!(column(&mut s, "SELECT count(*)::text FROM t"), "6");
}

/// The probe of such an index comes after that of an exclusion constraint, whose locks it must not wait
/// under. Results from PostgreSQL 18.6.
#[test]
fn on_conflict_arbitrates_beside_an_exclusion_constraint() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE TABLE both_kinds (id int4, span int4range, EXCLUDE USING gist (span WITH &&));
        CREATE UNIQUE INDEX both_abs ON both_kinds (id abs_ops);
        INSERT INTO both_kinds VALUES (5, '[1,10)');
        INSERT INTO both_kinds VALUES (-5, '[20,30)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (6, '[5,6)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (-7, '[40,50)') ON CONFLICT DO NOTHING;
        INSERT INTO both_kinds VALUES (-5, '[60,70)') ON CONFLICT (id) DO UPDATE SET id = 8");
    let other = "INSERT INTO both_kinds VALUES (-8, '[70,80)') ON CONFLICT ON CONSTRAINT both_kinds_span_excl DO NOTHING";
    let (_, message) = failure(&mut s, other);
    assert_eq!(message, "duplicate key value violates unique constraint \"both_abs\"");
    assert_eq!(column(&mut s, "SELECT string_agg(id || ' ' || span, ', ' ORDER BY id) FROM both_kinds"), "-7 [40,50), 8 [1,10)");
}

#[test]
fn a_hash_class_hashes_with_its_function() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(
        &mut s,
        "CREATE FUNCTION abs_hash(int4) RETURNS int4 LANGUAGE sql IMMUTABLE STRICT AS 'SELECT abs($1) % 2';
         CREATE OPERATOR CLASS abs_hash_ops FOR TYPE int4 USING hash AS OPERATOR 1 |=|, FUNCTION 1 abs_hash(int4);
         CREATE INDEX t_hash ON t USING hash (v abs_hash_ops);
         SET enable_seqscan = off",
    );
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE v |=| 3");
    assert!(plan.contains("t_hash"), "{plan}");
    assert_eq!(column(&mut s, "SELECT id::text FROM t WHERE v |=| 3 ORDER BY id"), "1 6");
}

#[test]
fn a_user_access_method_works_as_its_handler() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD tree2 TYPE INDEX HANDLER bthandler;
         CREATE TABLE t (id int4, v text);
         INSERT INTO t VALUES (1, 'b'), (2, 'a')",
    );
    let (code, message) = failure(&mut s, "CREATE INDEX t_id ON t USING tree2 (id)");
    assert_eq!(code, "42704");
    assert_eq!(message, "data type integer has no default operator class for access method \"tree2\"");
    run(
        &mut s,
        "CREATE OPERATOR CLASS int4_tree2 DEFAULT FOR TYPE int4 USING tree2 AS
             OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4)",
    );
    run(&mut s, "CREATE UNIQUE INDEX t_id ON t USING tree2 (id); SET enable_seqscan = off");
    assert_eq!(
        column(&mut s, "SELECT pg_get_indexdef('t_id'::regclass)"),
        "CREATE UNIQUE INDEX t_id ON public.t USING tree2 (id)"
    );
    assert_eq!(column(&mut s, "SELECT v FROM t WHERE id = 2"), "a");
    let error = s.simple_query("DROP ACCESS METHOD tree2").err().expect("the index needs the class");
    assert_eq!(error.sqlstate.code(), "2BP01");
    assert_eq!(error.message, "cannot drop access method tree2 because other objects depend on it");
    assert_eq!(
        error.detail.as_deref(),
        Some("index t_id depends on operator class int4_tree2 for access method tree2")
    );
    run(&mut s, "DROP ACCESS METHOD tree2 CASCADE");
    assert_eq!(column(&mut s, "SELECT count(*)::text FROM pg_class WHERE relname = 't_id'"), "0");
}

#[test]
fn an_exclusion_constraint_depends_on_what_its_index_uses() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD hash2 TYPE INDEX HANDLER hashhandler;
         CREATE OPERATOR CLASS int4_hash2 DEFAULT FOR TYPE int4 USING hash2 AS OPERATOR 1 =, FUNCTION 1 hashint4(int4);
         CREATE FUNCTION positive(int4) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT $1 > 0';
         CREATE TABLE ex (id int4, n int4, CONSTRAINT ex_id EXCLUDE USING hash2 (id WITH =) WHERE (positive(n)))",
    );
    let detail = |s: &mut Session, sql: &str| s.simple_query(sql).err().and_then(|e| e.detail).unwrap_or_default();
    assert_eq!(
        detail(&mut s, "DROP ACCESS METHOD hash2"),
        "constraint ex_id on table ex depends on operator class int4_hash2 for access method hash2"
    );
    assert_eq!(
        detail(&mut s, "DROP FUNCTION positive(int4)"),
        "constraint ex_id on table ex depends on function positive(integer)"
    );
    let left = "SELECT count(*)::text FROM pg_class c JOIN pg_index i ON i.indexrelid = c.oid WHERE c.relname = 'ex_id'";
    assert_eq!(detail(&mut s, "ALTER TABLE ex DROP COLUMN n"), "constraint ex_id on table ex depends on column n of table ex");
    run(&mut s, "BEGIN; ALTER TABLE ex DROP COLUMN n CASCADE");
    assert_eq!(column(&mut s, left), "0");
    run(&mut s, "ROLLBACK; DROP ACCESS METHOD hash2 CASCADE");
    assert_eq!(column(&mut s, left), "0");
    run(&mut s, "INSERT INTO ex VALUES (1, 1), (1, 1)");
}

#[test]
fn an_index_has_the_properties_of_the_handler_and_its_classes() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD gist2 TYPE INDEX HANDLER gisthandler;
         CREATE TABLE t (id int4, p point, shape polygon);
         CREATE INDEX t_gist ON t USING gist (shape, p) INCLUDE (id);
         CREATE INDEX t_sp ON t USING spgist (shape) INCLUDE (id)",
    );
    let am = "SELECT string_agg(coalesce(pg_indexam_has_property(a.oid, p)::text, '-'), ' ')
              FROM pg_am a, unnest(ARRAY['can_order', 'can_unique', 'CAN_multi_col', 'can_exclude', 'can_include', 'index_scan']) p
              WHERE amname = 'gist2'";
    assert_eq!(column(&mut s, am), "false false true true true -");
    let columns = "SELECT string_agg(coalesce(pg_index_column_has_property(i::regclass, k, p)::text, '-'), ' ' ORDER BY i, k, p)
                   FROM unnest(ARRAY['t_gist', 't_sp']) i, generate_series(0, 3) k,
                        unnest(ARRAY['distance_orderable', 'returnable', 'search_nulls']) p";
    assert_eq!(column(&mut s, columns), "- - - true false true true true true - - - - - - true false true - true - - - -");
}

#[test]
fn only_a_default_btree_becomes_a_key() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ACCESS METHOD tree2 TYPE INDEX HANDLER bthandler;
         CREATE OPERATOR CLASS int4_tree2 DEFAULT FOR TYPE int4 USING tree2 AS
             OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4);
         CREATE TABLE t (id int4, v text, c varchar(9) COLLATE \"C\");
         CREATE UNIQUE INDEX other ON t USING tree2 (id);
         CREATE UNIQUE INDEX pattern ON t (v text_pattern_ops);
         CREATE UNIQUE INDEX collated ON t (v COLLATE \"C\");
         CREATE UNIQUE INDEX plain ON t (id, v, c)",
    );
    let refused = |s: &mut Session, index: &str| failure(s, &format!("ALTER TABLE t ADD UNIQUE USING INDEX {index}"));
    assert_eq!(refused(&mut s, "other"), ("42809".to_string(), "index \"other\" is not a btree".to_string()));
    for index in ["pattern", "collated"] {
        let message = format!("index \"{index}\" column number 1 does not have default sorting behavior");
        assert_eq!(refused(&mut s, index), ("42809".to_string(), message));
    }
    run(&mut s, "ALTER TABLE t ADD PRIMARY KEY USING INDEX plain");
}

#[test]
fn a_method_of_the_wrong_kind_is_refused() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler");
    let class = "CREATE OPERATOR CLASS c FOR TYPE int4 USING heap2 AS OPERATOR 1 <";
    let expected = |name: &str, kind: &str| ("55000".to_string(), format!("access method \"{name}\" is not of type {kind}"));
    assert_eq!(failure(&mut s, class), expected("heap2", "INDEX"));
    assert_eq!(failure(&mut s, "SET default_table_access_method = btree"), expected("btree", "TABLE"));
    let missing = "invalid value for parameter \"default_table_access_method\": \"nope\"".to_string();
    for sql in ["SET default_table_access_method = nope", "SELECT set_config('default_table_access_method', 'nope', false)"] {
        assert_eq!(failure(&mut s, sql), ("22023".to_string(), missing.clone()));
    }
    run(&mut s, "SET default_table_access_method = heap2");
}

#[test]
fn a_built_in_key_beside_a_user_class_keeps_its_collation() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, ABS_CLASS);
    run(&mut s, "CREATE TABLE u (v int4, s text); INSERT INTO u VALUES (1, 'b'), (1, 'A'), (1, 'a'), (1, 'B');
        CREATE INDEX u_i ON u (v abs_ops, s COLLATE \"en-US-x-icu\"); SET enable_seqscan = off; SET enable_bitmapscan = off");
    let plan = column(&mut s, "EXPLAIN (COSTS OFF) SELECT s FROM u WHERE v |=| 1");
    assert!(plan.starts_with("Index Scan using u_i on u"), "{plan}");
    assert_eq!(column(&mut s, "SELECT s FROM u WHERE v |=| 1"), "a A b B");
}
