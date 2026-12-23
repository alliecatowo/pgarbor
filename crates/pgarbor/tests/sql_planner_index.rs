//! Btree indexes serve partial predicates, expression keys and `= ANY(array parameter)`.
//! Plans and results checked against PostgreSQL 18.6 with `enable_seqscan` and `enable_bitmapscan` off.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn plan(s: &mut Session, query: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {query}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.trim().to_string(),
            other => panic!("expected text: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ints(s: &mut Session, sql: &str) -> Vec<i32> {
    rows(s, sql)
        .iter()
        .map(|r| match r[0] {
            Datum::Int4(v) => v,
            ref other => panic!("expected int4: {other:?}"),
        })
        .collect()
}

#[test]
fn btree_serves_partial_expression_and_array_conditions() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(id int PRIMARY KEY, a int, name text, active bool);
         INSERT INTO t SELECT g, g % 5, 'N' || g, g % 2 = 0 FROM generate_series(1, 50) g;
         CREATE INDEX t_part ON t(a) WHERE active;
         CREATE INDEX t_low ON t(lower(name));
         CREATE INDEX t_big ON t(name) WHERE a > 1;
         SET enable_seqscan = off; SET enable_bitmapscan = off",
    )
    .expect("setup");

    assert_eq!(plan(&mut s, "SELECT * FROM t WHERE active AND a = 3"), "Index Scan using t_part on t\nIndex Cond: (a = 3)");
    assert_eq!(ints(&mut s, "SELECT id FROM t WHERE active AND a = 3 ORDER BY id"), [8, 18, 28, 38, 48]);
    // `a > 0` does not imply `a > 1`. `a = 3` does, so the whole of t_big has the rows; it does not imply
    // the predicate of t_part.
    assert!(plan(&mut s, "SELECT * FROM t WHERE name = 'N7' AND a > 1").contains("t_big"));
    assert!(plan(&mut s, "SELECT * FROM t WHERE name = 'N7' AND a > 0").starts_with("Seq Scan"));
    assert_eq!(plan(&mut s, "SELECT * FROM t WHERE a = 3"), "Index Scan using t_big on t\nFilter: (a = 3)");
    assert_eq!(ints(&mut s, "SELECT id FROM t WHERE a = 3 ORDER BY id"), [3, 8, 13, 18, 23, 28, 33, 38, 43, 48]);

    assert_eq!(
        plan(&mut s, "SELECT * FROM t WHERE lower(name) = 'n7'"),
        "Index Scan using t_low on t\nIndex Cond: (lower(name) = 'n7'::text)"
    );
    assert_eq!(ints(&mut s, "SELECT id FROM t WHERE lower(name) = 'n7'"), [7]);
    assert_eq!(ints(&mut s, "UPDATE t SET name = 'zz' WHERE lower(name) = 'n7' RETURNING id"), [7]);
    assert_eq!(ints(&mut s, "SELECT id FROM t WHERE lower(name) = 'zz'"), [7]);

    s.simple_query("PREPARE p(int[]) AS SELECT id FROM t WHERE id = ANY($1) ORDER BY id").expect("prepare");
    assert!(plan(&mut s, "EXECUTE p('{3,1,3,null}')").contains("Index Only Scan using t_pkey"));
    assert_eq!(ints(&mut s, "EXECUTE p('{3,1,3,null}')"), [1, 3]);
    assert!(rows(&mut s, "EXECUTE p(NULL)").is_empty());
    assert!(rows(&mut s, "EXECUTE p('{}')").is_empty());
}

#[test]
fn same_named_user_operator_cannot_prove_a_partial_index_predicate() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE FUNCTION reversed(int, int) RETURNS boolean LANGUAGE SQL IMMUTABLE STRICT AS 'SELECT $1 < $2';
         CREATE OPERATOR public.> (FUNCTION = reversed, LEFTARG = int, RIGHTARG = int);
         CREATE TABLE t(id int, x int);
         INSERT INTO t VALUES (1, -1), (1, 9);
         CREATE INDEX t_part ON t(id) WHERE x > 0;
         SET enable_seqscan = off; SET enable_bitmapscan = off",
    ).expect("setup");
    let query = "SELECT x FROM t WHERE id = 1 AND x OPERATOR(public.>) 0";
    assert_eq!(ints(&mut s, query), [-1]);
}

#[test]
fn user_equality_any_is_a_filter_not_an_index_probe() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE FUNCTION not_equal(int,int) RETURNS boolean LANGUAGE SQL IMMUTABLE STRICT AS 'SELECT $1 <> $2'; CREATE OPERATOR public.= (FUNCTION=not_equal,LEFTARG=int,RIGHTARG=int); CREATE TABLE t(a int PRIMARY KEY); INSERT INTO t VALUES (1),(2); SET search_path=public,pg_catalog; SET enable_seqscan=off; SET enable_bitmapscan=off").expect("setup");
    s.simple_query("PREPARE p(int[]) AS SELECT a FROM t WHERE a = ANY ($1)").expect("prepare");
    assert_eq!(ints(&mut s, "EXECUTE p(ARRAY[1])"), [2]);
    s.simple_query("PREPARE qualified(int[]) AS SELECT a FROM t WHERE a OPERATOR(public.=) ANY ($1)").expect("qualified prepare");
    assert_eq!(ints(&mut s, "EXECUTE qualified(ARRAY[1])"), [2]);
    assert_eq!(ints(&mut s, "SELECT a FROM t WHERE a OPERATOR(pg_catalog.=) ANY(ARRAY[1])"), [1]);
    s.simple_query("CREATE FUNCTION null_equal(int,int) RETURNS boolean LANGUAGE SQL IMMUTABLE AS 'SELECT $1 IS NOT DISTINCT FROM $2'; CREATE OPERATOR public.=== (FUNCTION=null_equal,LEFTARG=int,RIGHTARG=int)").expect("non-strict operator");
    assert_eq!(rows(&mut s, "SELECT NULL::int === SOME(ARRAY[1,NULL]), NULL::int OPERATOR(public.===) ALL(ARRAY[NULL::int]), 2 === ALL(ARRAY[2,NULL])"),
        vec![vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(false)]]);
    assert_eq!(rows(&mut s, "SELECT 2 OPERATOR(public.=) ANY(ARRAY[1,NULL]), 1 OPERATOR(public.=) ALL(ARRAY[1,NULL]), 2 OPERATOR(public.=) ALL(ARRAY[1,NULL]), NULL::int OPERATOR(public.=) ANY(ARRAY[]::int[]), NULL::int OPERATOR(public.=) ALL(ARRAY[]::int[])"),
        vec![vec![Datum::Bool(true), Datum::Bool(false), Datum::Null, Datum::Bool(false), Datum::Bool(true)]]);
}

/// PG 18.6 estimates 49168 rows below `x >= 950000` and 99777 below `x >= 900001` (10% of the table is in
/// the index): a condition that the index predicate and the scan share counts once.
#[test]
fn partial_index_costing_counts_the_predicate_once() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(x int, y int);
         INSERT INTO t SELECT g, g % 10 FROM generate_series(1, 20000) g;
         CREATE INDEX t_x ON t(x) WHERE x >= 18001;
         ANALYZE t;
         SET enable_seqscan = off; SET enable_indexscan = off",
    )
    .expect("setup");
    for (from, expected) in [(18001, 2000.0), (19001, 1000.0)] {
        let lines = rows(&mut s, &format!("EXPLAIN SELECT * FROM t WHERE x >= {from}"));
        let line = lines
            .iter()
            .find_map(|r| match &r[0] {
                Datum::Text(l) if l.contains("Bitmap Index Scan on t_x") => Some(l.clone()),
                _ => None,
            })
            .expect("a bitmap index scan");
        let estimate: f64 = line.split("rows=").nth(1).and_then(|r| r.split(' ').next()).expect("rows").parse().expect("number");
        assert!((estimate / expected - 1.0).abs() < 0.1, "x >= {from}: {line}");
    }
}

#[test]
fn an_index_that_holds_all_that_is_read_is_read_whole_for_a_bitmap() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    for sql in ["CREATE TABLE t (p point, w text)", "INSERT INTO t VALUES ('(1,1)', 'Worth'), (NULL, 'other')",
        "CREATE INDEX t_p ON t USING spgist (p)", "CREATE INDEX t_w ON t USING spgist (w)",
        "SET enable_seqscan = off", "SET enable_indexscan = off"] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
    }
    let whole = plan(&mut s, "SELECT count(*) FROM t");
    assert!(whole.starts_with("Aggregate\n->  Bitmap Heap Scan on t\n->  Bitmap Index Scan on t_"), "{whole}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(2)]]);
    assert_eq!(
        plan(&mut s, "SELECT count(*) FROM t WHERE starts_with(w, 'Wor')"),
        "Aggregate\n->  Bitmap Heap Scan on t\nFilter: starts_with(w, 'Wor'::text)\n->  Bitmap Index Scan on t_w\nIndex Cond: (w ^@ 'Wor'::text)"
    );
}

#[test]
fn null_tests_on_columns_that_cannot_be_null_are_decided_in_joins_and_per_inheritance_member() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    for sql in ["CREATE TABLE t (a int NOT NULL)", "CREATE TABLE p (a int)", "CREATE TABLE c () INHERITS (p)",
        "ALTER TABLE c ALTER a SET NOT NULL"] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
    }
    assert_eq!(
        plan(&mut s, "SELECT * FROM t x LEFT JOIN t y ON x.a IS NULL"),
        "Nested Loop Left Join\nJoin Filter: false\n->  Seq Scan on t x\n->  Result\nOne-Time Filter: false"
    );
    assert_eq!(plan(&mut s, "SELECT * FROM p WHERE a IS NULL"), "Seq Scan on p\nFilter: (a IS NULL)");
}

#[test]
fn any_of_other_integer_widths_and_inequalities_bound_an_index_scan() {
    let db = Database::in_memory().unwrap();
    let mut s = db.connect(None, SessionOptions::default()).unwrap();
    for sql in ["CREATE TABLE t (a int, b int)", "INSERT INTO t VALUES (1, 1), (4, 4), (7, 7)", "CREATE INDEX t_a ON t (a)",
        "SET enable_seqscan = off", "SET enable_bitmapscan = off"] {
        s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
    }
    for (cond, shown, found) in [
        ("a = ANY ('{1,4}'::bigint[])", "(a = ANY ('{1,4}'::bigint[]))", vec![1, 4]),
        ("a < ANY ('{2,5}'::int[])", "(a < ANY ('{2,5}'::integer[]))", vec![1, 4]),
    ] {
        let lines = plan(&mut s, &format!("SELECT a FROM t WHERE {cond}"));
        assert!(lines.ends_with(&format!("Index Cond: {shown}")), "{lines}");
        assert_eq!(ints(&mut s, &format!("SELECT a FROM t WHERE {cond} ORDER BY a")), found);
    }
    // Both columns equal the same constant, which leaves no join clause.
    let joined = plan(&mut s, "SELECT * FROM t x, t y WHERE x.a = 4 AND y.a = x.a");
    assert!(!joined.contains("x.a = y.a") && !joined.contains("y.a = x.a"), "{joined}");
}

#[test]
fn row_comparison_with_a_null_first_value_is_an_index_condition() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE r(a int, b int);
         INSERT INTO r SELECT g % 50, g FROM generate_series(1, 5000) g;
         CREATE INDEX r_a_b ON r(a, b);
         ANALYZE r;
         SET enable_seqscan = off; SET enable_bitmapscan = off",
    )
    .expect("setup");
    // The first value is NULL, so the comparison is NULL for every row: the index condition is kept and no row matches.
    assert_eq!(plan(&mut s, "SELECT * FROM r WHERE ROW(a, b) > ROW(NULL::int, 5)"), "Index Only Scan using r_a_b on r\nIndex Cond: (ROW(a, b) > ROW(NULL::integer, 5))");
    assert_eq!(ints(&mut s, "SELECT a FROM r WHERE ROW(a, b) > ROW(NULL::int, 5)"), Vec::<i32>::new());
}

#[test]
fn create_table_as_query_does_not_see_the_table_it_creates() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    // PostgreSQL runs the query before the table exists, so the count of its own catalog entry is 0.
    assert_eq!(ints(&mut s, "CREATE TABLE self_seen AS SELECT count(*)::int AS n FROM pg_class WHERE relname = 'self_seen'; SELECT n FROM self_seen"), [0]);
}
