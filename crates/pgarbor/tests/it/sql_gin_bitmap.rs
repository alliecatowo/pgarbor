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
        const VALUES: [&str; 10] =
            ["1", "2", "\"a\"", "null", "true", "[]", "{}", "[1,\"b\"]", "{\"b\":1}", "[{\"a\":\"b\"},[2]]"];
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

    /// A jsonpath that is a predicate, over `$` or (in a filter) `@`.
    fn predicate(&mut self, start: &str, depth: u32) -> String {
        const VALUES: [&str; 6] = ["1", "1.0", "\"a\"", "\"b\"", "null", "true"];
        let path = self.path(start, 0);
        let value = self.pick(&VALUES);
        match self.below(if depth == 0 { 7 } else { 11 }) {
            0..=2 => format!("{path} == {value}"),
            3 => format!("{value} == {path}"),
            4 => format!("{path} {} {value}", self.pick(&["!=", "<", ">="])),
            5 => format!("exists({path})"),
            6 => format!("{path} starts with \"a\""),
            7 => format!("!({})", self.predicate(start, depth - 1)),
            8 => format!("({}) is unknown", self.predicate(start, depth - 1)),
            n => {
                let op = if n == 9 { "&&" } else { "||" };
                format!("({}) {op} ({})", self.predicate(start, depth - 1), self.predicate(start, depth - 1))
            }
        }
    }

    /// A jsonpath of up to three accessors, with filters nested up to `depth`.
    fn path(&mut self, start: &str, depth: u32) -> String {
        let mut out = start.to_string();
        for _ in 0..self.below(4) {
            match self.below(if depth == 0 { 9 } else { 12 }) {
                0..=4 => out += self.pick(&[".a", ".b", ".c"]),
                5 => out += "[*]",
                6 => out += ".*",
                7 => out += ".**",
                8 => out += self.pick(&[".size()", "[0]", ".type()"]),
                _ => out += &format!(" ? ({})", self.predicate("@", depth - 1)),
            }
        }
        out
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

fn setup_gin_db() -> (Database, Rng) {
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
    (db, rng)
}

fn check_gin_range(rounds: std::ops::Range<usize>, mode_filter: u8) {
    let (db, mut rng) = setup_gin_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SET enable_seqscan = off").expect("set");
    for round in 0..60 {
        let active = rounds.contains(&round);
        for op in ["@>", "<@", "&&", "="] {
            let operand = rng.array();
            if active && (mode_filter & 1 != 0) {
                check(&mut s, "arrays", &format!("v {op} {operand}"));
            }
        }
        let doc = rng.document();
        if active && (mode_filter & 2 != 0) {
            check(&mut s, "docs", &format!("v @> {doc}"));
            check(&mut s, "paths", &format!("v @> {doc}"));
        }
        let key = rng.pick(&["a", "b", "c", "z"]);
        if active && (mode_filter & 2 != 0) {
            check(&mut s, "docs", &format!("v ? '{key}'"));
        }
        for op in ["?|", "?&"] {
            let keys = rng.keys();
            if active && (mode_filter & 2 != 0) {
                check(&mut s, "docs", &format!("v {op} {keys}"));
            }
        }
        let key = rng.pick(&["a", "b", "c", "z"]);
        if active && (mode_filter & 2 != 0) {
            check(&mut s, "docs", &format!("v ? ANY (ARRAY['{key}', 'b', NULL])"));
        }
        let other = rng.document();
        for table in ["docs", "paths"] {
            if active && (mode_filter & 2 != 0) {
                check(&mut s, table, &format!("v @> ANY (ARRAY[{doc}, {other}])"));
            }
            for _ in 0..4 {
                let mode = rng.pick(&["", "strict "]);
                let (path, predicate) = (rng.path("$", 2), rng.predicate("$", 2));
                let run_paths = (table == "docs" && mode_filter & 4 != 0)
                    || (table == "paths" && mode_filter & 8 != 0);
                if active && run_paths {
                    check(&mut s, table, &format!("v @? '{mode}{path}'"));
                    check(&mut s, table, &format!("v @@ '{mode}{path}'"));
                    check(&mut s, table, &format!("v @@ '{mode}{predicate}'"));
                }
            }
        }
    }
}

#[test]
fn gin_scans_arrays_match_seqscan() {
    check_gin_range(0..60, 1);
}

#[test]
fn gin_scans_jsonb_contains_and_keys_match_seqscan() {
    check_gin_range(0..60, 2);
}

#[test]
fn gin_scans_jsonb_ops_paths_match_seqscan() {
    check_gin_range(0..60, 4);
}

#[test]
fn gin_scans_jsonb_path_ops_paths_match_seqscan() {
    check_gin_range(0..60, 8);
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

    let cases: [(&str, &[&str]); 8] = [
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
        (
            "SELECT id FROM t WHERE d @? '$.a'",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (d @? '$.\"a\"'::jsonpath)",
                "  ->  Bitmap Index Scan on t_d",
                "        Index Cond: (d @? '$.\"a\"'::jsonpath)",
            ],
        ),
        (
            "SELECT id FROM t WHERE d @@ '$.a==1'",
            &[
                "Bitmap Heap Scan on t",
                "  Recheck Cond: (d @@ '($.\"a\" == 1)'::jsonpath)",
                "  ->  Bitmap Index Scan on t_d",
                "        Index Cond: (d @@ '($.\"a\" == 1)'::jsonpath)",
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

/// Plans of PostgreSQL 18.6 for the same tables after ANALYZE (PGArbor has no statistics to need it).
#[test]
fn joins_look_outer_rows_up_in_a_gin_index() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(id int, a int[], d jsonb, c int);
         CREATE INDEX t_a ON t USING gin (a);
         CREATE INDEX t_d ON t USING gin (d);
         CREATE TABLE o(x int, k text, arr int[]);
         INSERT INTO t SELECT g, ARRAY[g % 9, g % 7], jsonb_build_object('k' || (g % 6), 1), g % 5
           FROM generate_series(1, 60) g;
         INSERT INTO t VALUES (61, NULL, NULL, NULL), (62, '{}', '{}', 9);
         INSERT INTO o SELECT g, 'k' || g, ARRAY[g, g + 1] FROM generate_series(1, 12) g;
         INSERT INTO o VALUES (13, NULL, NULL), (NULL, 'k1', '{}')",
    )
    .expect("setup");

    let queries = [
        "SELECT t.id, o.x FROM o JOIN t ON t.a @> ARRAY[o.x]",
        "SELECT t.id, o.x FROM t JOIN o ON t.a @> ARRAY[o.x] AND t.c > o.x",
        "SELECT t.id, o.x FROM o LEFT JOIN t ON t.d ? o.k AND o.x > 3",
        "SELECT t.id, o.x FROM t RIGHT JOIN o ON t.d ? o.k AND t.c > o.x",
        "SELECT o.x FROM o WHERE EXISTS (SELECT 1 FROM t WHERE t.a && o.arr)",
        "SELECT o.x FROM o WHERE NOT EXISTS (SELECT 1 FROM t WHERE o.arr <@ t.a AND t.c > o.x)",
        "SELECT t.id, o.x, p.x FROM o JOIN t ON t.a && o.arr JOIN o p ON p.x = t.c",
    ];
    for sql in queries {
        let sorted = format!("SELECT * FROM ({sql}) q ORDER BY q::text");
        s.simple_query("SET enable_bitmapscan = off").expect("set");
        let expected = rows(&mut s, &sorted);
        s.simple_query("SET enable_bitmapscan = on").expect("set");
        assert_eq!(rows(&mut s, &sorted), expected, "{sql}");
        assert!(!expected.is_empty(), "{sql}");
    }

    assert_eq!(
        plan(&mut s, queries[2]),
        [
            "Nested Loop Left Join",
            "  Join Filter: (o.x > 3)",
            "  ->  Seq Scan on o",
            "  ->  Bitmap Heap Scan on t",
            "        Recheck Cond: (d ? o.k)",
            "        ->  Bitmap Index Scan on t_d",
            "              Index Cond: (d ? o.k)",
        ]
    );
    // PostgreSQL pulls NOT EXISTS up into a Nested Loop Anti Join. PGArbor does not pull sub-links up
    // yet (`pull_up_sublinks`), so only the index search inside the sub-plan is checked.
    let anti = plan(&mut s, queries[5]);
    assert!(anti.iter().any(|line| line.trim() == "->  Bitmap Index Scan on t_a"), "{anti:?}");

    // The join finds the target row of an UPDATE and of a MERGE through the index too.
    s.simple_query(
        "UPDATE t SET c = 100 FROM o WHERE t.a @> ARRAY[o.x] AND o.x = 8;
         MERGE INTO t USING (SELECT x FROM o WHERE x = 7) m ON t.a @> ARRAY[m.x]
           WHEN MATCHED THEN UPDATE SET c = 200 WHEN NOT MATCHED THEN DO NOTHING",
    )
    .expect("write");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM t WHERE (c = 100) <> (a @> '{8}' AND NOT a @> '{7}')"),
        [[Datum::Int8(0)]]
    );
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t WHERE c = 100"), [[Datum::Int8(6)]]);
}
