//! A GIN index changes the plan of a query, never its rows: every indexable operator is compared with
//! the same query under `enable_bitmapscan = off` on random arrays and documents.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

/// Deterministic xorshift, so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick(&mut self, items: &[&'static str]) -> &'static str {
        items[self.below(items.len() as u64) as usize]
    }

    /// Up to `max` of `items`, joined by commas: empty lists and repeats included.
    fn list(&mut self, items: &[&'static str], max: u64) -> String {
        (0..self.below(max + 1)).map(|_| self.pick(items)).collect::<Vec<_>>().join(",")
    }

    fn array(&mut self) -> String {
        if self.below(10) == 0 {
            return "NULL::int[]".into();
        }
        format!("'{{{}}}'::int[]", self.list(&["1", "2", "3", "4", "NULL"], 3))
    }

    fn document(&mut self) -> String {
        const KEYS: [&str; 3] = ["a", "b", "c"];
        const VALUES: [&str; 8] = ["1", "2", "\"a\"", "null", "true", "[]", "{}", "[1,\"b\"]"];
        match self.below(10) {
            0 => "NULL::jsonb".into(),
            1 => format!("'{}'::jsonb", self.pick(&VALUES)),
            2 => format!("'[{}]'::jsonb", self.list(&VALUES, 3)),
            _ => {
                let members = (0..self.below(3))
                    .map(|_| format!("\"{}\":{}", self.pick(&KEYS), self.pick(&VALUES)))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("'{{{members}}}'::jsonb")
            }
        }
    }

    fn keys(&mut self) -> String {
        format!("'{{{}}}'::text[]", self.list(&["a", "b", "c", "NULL"], 3))
    }
}

/// The lines of `EXPLAIN (COSTS OFF)`.
fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => line.to_string(),
            other => panic!("{sql}: expected a plan line, got {other:?}"),
        })
        .collect()
}

fn check(s: &mut Session, table: &str, qual: &str) {
    let query = format!("SELECT id FROM {table} WHERE {qual} ORDER BY id");
    s.simple_query("SET enable_bitmapscan = off").expect("set");
    let expected = rows(s, &query);
    s.simple_query("SET enable_bitmapscan = on").expect("set");
    assert_eq!(rows(s, &query), expected, "{table}: {qual}");
    // A NULL operand can fold the scan away.
    if !qual.contains("NULL::") {
        let plan = format!("{:?}", rows(s, &format!("EXPLAIN (COSTS OFF) {query}")));
        assert!(plan.contains("Bitmap Index Scan"), "{table}: {qual}: {plan}");
    }
}

#[test]
fn gin_scans_return_the_rows_of_a_sequential_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE arrays(id int, v int[]);
         CREATE TABLE docs(id int, v jsonb);
         CREATE TABLE paths(id int, v jsonb);
         CREATE INDEX ON arrays USING gin (v);
         CREATE INDEX ON docs USING gin (v);
         CREATE INDEX ON paths USING gin (v jsonb_path_ops);
         SET enable_seqscan = off",
    )
    .expect("setup");

    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for id in 0..150 {
        let (array, doc) = (rng.array(), rng.document());
        s.simple_query(&format!(
            "INSERT INTO arrays VALUES ({id}, {array});
             INSERT INTO docs VALUES ({id}, {doc});
             INSERT INTO paths VALUES ({id}, {doc})"
        ))
        .expect("insert");
    }
    // The index follows later writes too.
    for table in ["arrays", "docs", "paths"] {
        let value = if table == "arrays" { rng.array() } else { rng.document() };
        s.simple_query(&format!(
            "UPDATE {table} SET v = {value} WHERE id % 7 = 0;
             DELETE FROM {table} WHERE id % 11 = 0"
        ))
        .expect("write");
    }

    for _ in 0..60 {
        for op in ["@>", "<@", "&&", "="] {
            let operand = rng.array();
            check(&mut s, "arrays", &format!("v {op} {operand}"));
        }
        let doc = rng.document();
        check(&mut s, "docs", &format!("v @> {doc}"));
        check(&mut s, "paths", &format!("v @> {doc}"));
        let key = rng.pick(&["a", "b", "c", "z"]);
        check(&mut s, "docs", &format!("v ? '{key}'"));
        for op in ["?|", "?&"] {
            let keys = rng.keys();
            check(&mut s, "docs", &format!("v {op} {keys}"));
        }
        let key = rng.pick(&["a", "b", "c", "z"]);
        check(&mut s, "docs", &format!("v ? ANY (ARRAY['{key}', 'b', NULL])"));
        let other = rng.document();
        for table in ["docs", "paths"] {
            check(&mut s, table, &format!("v @> ANY (ARRAY[{doc}, {other}])"));
        }
    }
}

/// Plans of PostgreSQL 18.6 for the same tables and settings.
#[test]
fn gin_conditions_are_listed_by_key_column_and_rechecked_as_written() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(id int, a int[], b int[], d jsonb, c int);
         CREATE INDEX t_ab ON t USING gin (a, b);
         CREATE INDEX t_d ON t USING gin (d);
         CREATE TABLE p(a int[], c int, k int);
         CREATE INDEX p_a ON p USING gin (a) WHERE c = 1;
         SET enable_seqscan = off",
    )
    .expect("setup");

    let cases: [(&str, &[&str]); 6] = [
        (
            "SELECT id FROM t WHERE b && '{3}' AND a @> '{1}' AND '{2}' <@ a",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: ((a @> '{1}'::integer[]) AND ('{2}'::integer[] <@ a) AND (b && '{3}'::integer[]))",
                "  ->  Bitmap Index Scan on t_ab",
                "        Index Cond: ((a @> '{1}'::integer[]) AND (a @> '{2}'::integer[]) AND (b && '{3}'::integer[]))",
            ],
        ),
        (
            "SELECT id FROM t WHERE '{1}' <@ a OR '{2}' <@ a",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (('{1}'::integer[] <@ a) OR ('{2}'::integer[] <@ a))",
                "  ->  BitmapOr",
                "        ->  Bitmap Index Scan on t_ab",
                "              Index Cond: (a @> '{1}'::integer[])",
                "        ->  Bitmap Index Scan on t_ab",
                "              Index Cond: (a @> '{2}'::integer[])",
            ],
        ),
        (
            "SELECT id FROM t WHERE a IS NOT NULL AND a @> '{1}'",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (a @> '{1}'::integer[])",
                "  ->  Bitmap Index Scan on t_ab",
                "        Index Cond: (a @> '{1}'::integer[])",
            ],
        ),
        (
            "SELECT 1 FROM p WHERE a @> '{1}' AND c = 1 AND k = 2 AND a IS NOT NULL",
            &[
                "Bitmap Heap Scan on p",
                "  Recheck Cond: ((a @> '{1}'::integer[]) AND (c = 1))",
                "  Filter: (k = 2)",
                "  ->  Bitmap Index Scan on p_a",
                "        Index Cond: (a @> '{1}'::integer[])",
            ],
        ),
        (
            "SELECT id FROM t WHERE d ? ANY (ARRAY['a', 'b'])",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (d ? ANY ('{a,b}'::text[]))",
                "  ->  Bitmap Index Scan on t_d",
                "        Index Cond: (d ? ANY ('{a,b}'::text[]))",
            ],
        ),
        // One search per element is left to the filter next to a condition that takes one search.
        (
            "SELECT id FROM t WHERE d @> ANY (ARRAY['{\"a\":1}']::jsonb[]) AND d ? 'x'",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (d ? 'x'::text)",
                "  Filter: (d @> ANY ('{\"{\\\"a\\\": 1}\"}'::jsonb[]))",
                "  ->  Bitmap Index Scan on t_d",
                "        Index Cond: (d ? 'x'::text)",
            ],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(plan(&mut s, sql), expected, "{sql}");
    }
}
