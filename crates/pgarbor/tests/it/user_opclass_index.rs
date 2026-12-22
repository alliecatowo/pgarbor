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
    assert_eq!(failure(&mut s, "DROP ACCESS METHOD tree2").0, "2BP01");
    run(&mut s, "DROP ACCESS METHOD tree2 CASCADE");
    assert_eq!(column(&mut s, "SELECT count(*)::text FROM pg_class WHERE relname = 't_id'"), "0");
}
