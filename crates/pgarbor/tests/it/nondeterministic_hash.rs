//! A string under a nondeterministic collation hashes as PostgreSQL hashes it: the ICU sort key and its NUL.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn hashes_and_hash_partitions_are_postgresqls() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    let hashes = "SELECT hashtext(x COLLATE ci) FROM (VALUES ('abc'), ('ABC'), ('def'), ('q'), ('é'), (''), ('ß')) v(x)";
    assert_eq!(seen(s, hashes), "-1523066362; -1523066362; -1776210172; 494671295; -1581544939; 1324868424; 524080475");
    let other = "SELECT hashtextextended('abc' COLLATE ci, 7), hashbpchar('abc  '::bpchar COLLATE ci)";
    assert_eq!(seen(s, other), "-7768826866674857714|-1523066362");
    execute(s, "CREATE TABLE ph(k text COLLATE ci, n int) PARTITION BY HASH (k)");
    for r in 0..4 {
        execute(s, &format!("CREATE TABLE ph{r} PARTITION OF ph FOR VALUES WITH (MODULUS 4, REMAINDER {r})"));
    }
    execute(s, "INSERT INTO ph VALUES ('ABC',1), ('abc',2), ('Def',3), ('DEF',4), ('q',5), ('Q',6), ('é',7), (E'e\\u0301',8)");
    let placed = "SELECT tableoid::regclass::text, n FROM ph ORDER BY n";
    let placed = seen(s, placed);
    assert_eq!(placed, "ph0|1; ph0|2; ph2|3; ph2|4; ph2|5; ph2|6; ph1|7; ph1|8");
}
