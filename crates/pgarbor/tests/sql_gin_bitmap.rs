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
    }
}
