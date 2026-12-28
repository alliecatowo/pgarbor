//! Generated joins of two to six system catalogs with semijoins, antijoins, outer joins, functions in FROM,
//! `ORDER BY` and `LIMIT`. No setting of the planner may raise an error or change the rows.
use pgarbor::{Database, Session, StatementResult};
use pgarbor_types::Datum;

use crate::support::{execute, session};

/// Cases of an ordinary run. `PGARBOR_JOIN_CASES=2000` runs a long one, best in a release build.
const CASES: usize = 36;

const SETTINGS: [&[&str]; 8] = [
    &[],
    &["enable_nestloop"],
    &["enable_hashjoin"],
    &["enable_mergejoin"],
    &["enable_hashjoin", "enable_mergejoin"],
    &["enable_hashagg", "enable_memoize"],
    &["enable_seqscan", "enable_material"],
    &["enable_indexscan", "enable_indexonlyscan", "enable_bitmapscan"],
];

const SETUP: [&str; 14] = [
    "CREATE TABLE parted (id int8 PRIMARY KEY, ref int8 REFERENCES parted) PARTITION BY RANGE (id)",
    "CREATE TABLE part1 PARTITION OF parted FOR VALUES FROM (0) TO (10)",
    "CREATE TABLE part2 PARTITION OF parted FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id)",
    "CREATE TABLE part21 PARTITION OF part2 FOR VALUES FROM (10) TO (15)",
    "CREATE TABLE base (a int PRIMARY KEY, b text UNIQUE)",
    "CREATE TABLE child (c int) INHERITS (base)",
    "CREATE TABLE other (x int REFERENCES base, y text CHECK (y <> ''))",
    "CREATE INDEX other_x ON other (x)",
    "CREATE INDEX other_lower ON other (lower(y))",
    "CREATE DOMAIN posint AS int CHECK (VALUE > 0)",
    "CREATE TYPE pair AS (l int, r text)",
    "CREATE TABLE typed (p pair, n posint)",
    "CREATE VIEW v AS SELECT a, b FROM base",
    "CREATE FUNCTION twice(int) RETURNS int LANGUAGE sql AS 'SELECT $1 * 2'",
];

/// Catalogs, the columns read from each, and the condition that keeps a catalog to the rows of this test.
const CATALOGS: [(&str, &[&str], &str); 9] = [
    ("pg_class", &["oid", "relname", "relkind"], "{}.relnamespace = 'public'::regnamespace"),
    ("pg_constraint", &["conname", "contype", "convalidated"], "{}.connamespace = 'public'::regnamespace"),
    ("pg_index", &["indexrelid", "indisunique"], "{}.indrelid >= 16384"),
    ("pg_attribute", &["attname", "attnum", "attrelid"], "{}.attrelid >= 16384"),
    ("pg_type", &["typname", "typtype"], "{}.oid >= 16384"),
    ("pg_proc", &["proname", "pronargs"], "{}.oid >= 16384"),
    ("pg_namespace", &["nspname"], "{}.nspname = 'public'"),
    ("pg_depend", &["deptype", "objid", "refobjid"], "{}.objid >= 16384"),
    ("pg_inherits", &["inhrelid", "inhseqno"], "{}.inhrelid >= 16384"),
];

/// Columns that name rows of one another. The last field says that at most one row of the second catalog has
/// the value, so that the join needs no other condition to stay small.
const EDGES: [(usize, &str, usize, &str, bool); 24] = [
    (0, "relnamespace", 6, "oid", true),
    (0, "reltype", 4, "oid", true),
    (1, "conrelid", 0, "oid", true),
    (1, "confrelid", 0, "oid", true),
    (1, "conindid", 0, "oid", true),
    (1, "conindid", 2, "indexrelid", true),
    (1, "conparentid", 1, "oid", true),
    (1, "connamespace", 6, "oid", true),
    (1, "contypid", 4, "oid", true),
    (2, "indexrelid", 0, "oid", true),
    (2, "indrelid", 0, "oid", true),
    (3, "attrelid", 0, "oid", true),
    (3, "atttypid", 4, "oid", true),
    (4, "typrelid", 0, "oid", true),
    (4, "typnamespace", 6, "oid", true),
    (4, "typinput", 5, "oid", true),
    (5, "pronamespace", 6, "oid", true),
    (5, "prorettype", 4, "oid", true),
    (7, "objid", 0, "oid", true),
    (7, "refobjid", 0, "oid", true),
    (7, "objid", 1, "oid", true),
    (7, "refobjid", 4, "oid", true),
    (8, "inhrelid", 0, "oid", true),
    (8, "inhparent", 0, "oid", true),
];

/// Columns of each catalog that hold the OID of a relation.
const RELATION_COLUMNS: [(usize, &str); 8] =
    [(0, "oid"), (1, "conrelid"), (1, "confrelid"), (2, "indrelid"), (2, "indexrelid"), (3, "attrelid"), (8, "inhrelid"), (7, "objid")];

/// Sets of relations: functions in FROM and sub-queries, some with a cast or a computed value.
const RELATIONS: [&str; 8] = [
    "SELECT relid FROM pg_partition_tree('parted')",
    "SELECT relid FROM pg_partition_tree('parted') WHERE isleaf",
    "SELECT relid::oid FROM pg_partition_ancestors('part21') AS f(relid)",
    "SELECT parentrelid FROM pg_partition_tree('parted')",
    "SELECT inhrelid FROM pg_inherits WHERE inhparent = 'base'::regclass OR inhparent = 'parted'::regclass",
    "SELECT unnest(ARRAY['base', 'other', 'parted', 'base']::regclass[])",
    "SELECT (relid::oid::int8)::oid FROM pg_partition_tree('parted')",
    "SELECT i.indrelid FROM pg_index i JOIN pg_class k ON k.oid = i.indexrelid WHERE i.indisunique",
];

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

struct Query {
    from: String,
    wheres: Vec<String>,
    /// Alias and catalog of every relation whose columns can be read.
    aliases: Vec<(String, usize)>,
}

fn restriction(catalog: usize, alias: &str) -> String {
    CATALOGS[catalog].2.replace("{}", alias)
}

fn joined(r: &mut Random) -> Query {
    let first = [0, 0, 1, 1, 2, 3, 7, 8][r.below(8)];
    let size = 2 + r.below(5);
    let mut q = Query { from: format!("{} t0", CATALOGS[first].0), wheres: vec![restriction(first, "t0")], aliases: vec![("t0".into(), first)] };
    while q.aliases.len() < size {
        let (of, catalog) = q.aliases[r.below(q.aliases.len())].clone();
        // Edges that start at the chosen relation, in either direction.
        let steps: Vec<(&str, usize, &str, bool)> = EDGES
            .iter()
            .filter(|e| e.0 == catalog)
            .map(|e| (e.1, e.2, e.3, e.4))
            .chain(EDGES.iter().filter(|e| e.2 == catalog).map(|e| (e.3, e.0, e.1, false)))
            .collect();
        if steps.is_empty() {
            continue;
        }
        let (mine, next, theirs, one) = steps[r.below(steps.len())];
        let alias = format!("t{}", q.aliases.len());
        let mut on = format!("{alias}.{theirs} = {of}.{mine}");
        let left = r.below(3) == 0;
        let restrict = (!one || r.below(3) == 0).then(|| restriction(next, &alias));
        if left {
            if let Some(extra) = restrict {
                on = format!("{on} AND {extra}");
            }
            q.from = format!("{} LEFT JOIN {} {alias} ON {on}", q.from, CATALOGS[next].0);
        } else {
            q.from = format!("{} JOIN {} {alias} ON {on}", q.from, CATALOGS[next].0);
            q.wheres.extend(restrict);
        }
        q.aliases.push((alias, next));
    }
    q
}

fn filter(r: &mut Random, q: &Query, n: usize) -> Option<String> {
    let (alias, catalog) = &q.aliases[r.below(q.aliases.len())];
    let columns: Vec<&str> = RELATION_COLUMNS.iter().filter(|c| c.0 == *catalog).map(|c| c.1).collect();
    if columns.is_empty() {
        return None;
    }
    let column = format!("{alias}.{}", columns[r.below(columns.len())]);
    let set = RELATIONS[r.below(RELATIONS.len())];
    let s = format!("s{n}");
    let not = if r.below(4) == 0 { "NOT " } else { "" };
    Some(match r.below(5) {
        0 | 1 => format!("{column} IN ({set})"),
        2 => format!("{not}EXISTS (SELECT 1 FROM pg_index {s} WHERE {s}.indrelid = {column})"),
        3 => format!("{not}EXISTS (SELECT 1 FROM pg_attribute {s} JOIN pg_type {s}t ON {s}t.oid = {s}.atttypid WHERE {s}.attrelid = {column} AND {s}t.typname = 'text')"),
        _ => format!("{column} IN (SELECT {s}.conrelid FROM pg_constraint {s} JOIN pg_class {s}c ON {s}c.oid = {s}.conrelid)"),
    })
}

fn statement(r: &mut Random) -> String {
    let mut q = joined(r);
    // A function in FROM joined like a table.
    let mut function = None;
    if r.below(5) == 0 {
        let (alias, catalog) = q.aliases[r.below(q.aliases.len())].clone();
        if let Some((_, column)) = RELATION_COLUMNS.iter().find(|c| c.0 == catalog) {
            let kind = if r.below(3) == 0 { "LEFT JOIN" } else { "JOIN" };
            q.from = format!("{} {kind} pg_partition_tree('parted') pt ON pt.relid = {alias}.{column}", q.from);
            function = Some("pt.level");
        }
    }
    for n in 0..r.below(3) {
        let made = filter(r, &q, n);
        q.wheres.extend(made);
    }
    let mut output = Vec::new();
    for (alias, catalog) in &q.aliases {
        let columns = CATALOGS[*catalog].1;
        output.push(format!("{alias}.{}", columns[r.below(columns.len())]));
    }
    output.extend(function.map(String::from));
    let order: Vec<String> = (1..=output.len()).map(|i| i.to_string()).collect();
    let limit = if r.below(3) == 0 { format!(" LIMIT {}", 1 + r.below(10)) } else { String::new() };
    format!("SELECT {} FROM {} WHERE {} ORDER BY {}{limit}", output.join(", "), q.from, q.wheres.join(" AND "), order.join(", "))
}

fn run(s: &mut Session, sql: &str, off: &[&str]) -> Vec<Vec<Datum>> {
    for name in off {
        execute(s, &format!("SET {name} = off"));
    }
    let output = s.simple_query(sql).unwrap_or_else(|e| panic!("{off:?} off: {sql}: {e:?}"));
    for name in off {
        execute(s, &format!("RESET {name}"));
    }
    match output.into_iter().next().map(|o| o.result) {
        Some(StatementResult::Rows { rows, .. }) => rows,
        other => panic!("expected rows for {sql}: {other:?}"),
    }
}

fn run_catalog_join_slice(shard: usize, shards: usize) {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in SETUP {
        execute(&mut s, sql);
    }
    execute(&mut s, "ANALYZE");
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let cases = std::env::var("PGARBOR_JOIN_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(CASES);
    let mut checked = 0;
    let mut with_rows = 0;
    for case in 0..cases {
        let sql = statement(&mut r);
        if case % shards != shard {
            continue;
        }
        checked += 1;
        let first = run(&mut s, &sql, SETTINGS[0]);
        with_rows += usize::from(!first.is_empty());
        // The default plan and three of the others, so that every setting meets hundreds of queries.
        for k in 0..3 {
            let off = SETTINGS[1 + (case + 2 * k) % (SETTINGS.len() - 1)];
            assert_eq!(run(&mut s, &sql, off), first, "{off:?} off: {sql}");
        }
    }
    assert!(with_rows >= checked / 6, "only {with_rows} of {checked} queries return rows");
}

#[test]
fn generated_catalog_joins_shard_0() { run_catalog_join_slice(0, 4); }

#[test]
fn generated_catalog_joins_shard_1() { run_catalog_join_slice(1, 4); }

#[test]
fn generated_catalog_joins_shard_2() { run_catalog_join_slice(2, 4); }

#[test]
fn generated_catalog_joins_shard_3() { run_catalog_join_slice(3, 4); }
