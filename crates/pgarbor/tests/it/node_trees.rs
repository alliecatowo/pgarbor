//! `pg_node_tree` columns read as PostgreSQL 18.7's node trees. `node_trees.tsv` is the server's own output
//! for the objects of `node_trees.sql`, locations written as -1.

use crate::support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

const QUERIES: &[(&str, &str)] = &[
    ("pol", "SELECT polname, polqual::text FROM pg_policy"),
    ("def", "SELECT a.attname, d.adbin::text FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum"),
    ("con", "SELECT conname, conbin::text FROM pg_constraint WHERE conbin IS NOT NULL"),
    ("idx", "SELECT c.relname, indexprs::text || ' | ' || coalesce(indpred::text, '') FROM pg_index i JOIN pg_class c ON c.oid = indexrelid"),
    ("bound", "SELECT relname, relpartbound::text FROM pg_class WHERE relpartbound IS NOT NULL"),
    ("part", "SELECT partrelid::regclass::text, partexprs::text FROM pg_partitioned_table WHERE partexprs IS NOT NULL"),
    ("proc", "SELECT proname, coalesce(proargdefaults::text, '') || ' | ' || coalesce(prosqlbody::text, '') FROM pg_proc WHERE proname = 'f_def'"),
    ("tg", "SELECT tgname, tgqual::text FROM pg_trigger WHERE tgname = 'tg'"),
    ("type", "SELECT typname, typdefaultbin::text FROM pg_type WHERE typname = 'dt'"),
    ("stat", "SELECT stxname, stxexprs::text FROM pg_statistic_ext"),
    ("pub", "SELECT 'pub', prqual::text FROM pg_publication_rel"),
    ("rule", "SELECT rulename, ev_qual::text FROM pg_rewrite WHERE rulename = 'ru'"),
];

fn text(d: &Datum) -> &str {
    d.as_str().unwrap_or("")
}

#[test]
fn trees_are_postgresqls_and_pg_get_expr_reads_them_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(&dir.path().join("tree.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, include_str!("node_trees.sql"));
    let expected: Vec<Vec<&str>> = include_str!("node_trees.tsv").lines().map(|l| l.splitn(3, '\t').collect()).collect();
    assert!(expected.len() > 60);
    let mut wrong = Vec::new();
    for (kind, query) in QUERIES {
        let found = rows(&mut s, query);
        for want in expected.iter().filter(|w| w[0] == *kind) {
            let got = found.iter().find(|r| text(&r[0]) == want[1]).map(|r| text(&r[1]));
            if got.map(str::trim_end) != Some(want[2].trim_end()) {
                wrong.push(format!("{kind} {}: {got:?}", want[1]));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    let shown = rows(
        &mut s,
        "SELECT pg_get_expr(polqual, polrelid) FROM pg_policy WHERE polname = 'p001' \
         UNION ALL SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid = d.adrelid \
             AND a.attnum = d.adnum WHERE attname = 'd2' \
         UNION ALL SELECT pg_get_expr(indexprs, indrelid) FROM pg_index WHERE indexrelid = 'ix1'::regclass \
         UNION ALL SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'ph1'",
    );
    let shown: Vec<&str> = shown.iter().map(|r| text(&r[0])).collect();
    assert_eq!(shown, ["(s = 'a'::text)", "'x y'::text", "(i + 1), lower(s)", "FOR VALUES WITH (modulus 4, remainder 1)"]);

    let refused = s.simple_query("SELECT pg_get_expr('{CONST}', 0)").err().map(|e| format!("{e:?}"));
    assert!(refused.is_some_and(|m| m.contains("cannot accept a value of type pg_node_tree")));
}
