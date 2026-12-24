//! A GIN search for a tsquery reads the posting lists of its words, not the whole index.
use crate::support::{execute, seen, session};
use pgarbor::Database;

#[test]
fn tsquery_search_reads_the_entries_of_its_words() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE d(id int, v tsvector)");
    execute(&mut s, "INSERT INTO d SELECT g, to_tsvector('simple', 'w' || (g % 100) || ' k' || (g % 7)) FROM generate_series(1, 2000) g");
    execute(&mut s, "INSERT INTO d VALUES (0, ''), (-1, NULL), (-2, 'w5:1A k3:2')");
    execute(&mut s, "CREATE INDEX d_v ON d USING gin(v)");
    execute(&mut s, "SET enable_seqscan = off");
    for (query, count) in [
        ("w5", "21"),
        ("w5 & k3", "3"),
        ("w5 | w6", "41"),
        ("w9:*", "220"),
        ("w5 & !k3", "18"),
        ("w5 | !k3", "1718"),
        ("w5:A <-> k3", "1"),
        ("", "0"),
        ("zz:* & w5", "0"),
    ] {
        assert_eq!(seen(&mut s, &format!("SELECT count(*) FROM d WHERE v @@ '{query}'::tsquery")), count, "{query}");
    }
    let plan = seen(
        &mut s,
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) \
         SELECT count(*) FROM d WHERE v @@ 'w9:* & (k1 | k2)'::tsquery",
    );
    assert!(plan.contains("Bitmap Index Scan on d_v (actual rows=64.00 loops=1)"), "{plan}");
}
