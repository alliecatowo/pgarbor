//! A semijoin whose own condition reads nothing of one side still follows the semijoins done on that side. Results
//! are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn nested_sub_selects_whose_conditions_skip_a_table_find_a_join_order() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE a (id int, y int); CREATE TABLE b (x int); CREATE TABLE c (x int);
         INSERT INTO a VALUES (1, 1), (2, 2); INSERT INTO b VALUES (1), (2); INSERT INTO c VALUES (1);
         ANALYZE a; ANALYZE b; ANALYZE c",
    );
    let one = vec![vec![Datum::Int4(1)]];
    for (query, expected) in [
        (
            "SELECT id FROM a p WHERE p.y IN (SELECT c.x FROM c WHERE p.id > 0) AND p.y IN (SELECT b.x FROM b WHERE false)",
            Vec::new(),
        ),
        (
            "SELECT id FROM a p WHERE EXISTS (SELECT 1 FROM b WHERE b.x > 0 AND p.y IN (SELECT 1 FROM b s4
             WHERE s4.x > 0 AND p.y IN (SELECT x FROM c)))",
            one.clone(),
        ),
        (
            "SELECT id FROM a p WHERE EXISTS (SELECT 1 FROM c WHERE p.y IN (SELECT p.y FROM c s7 WHERE s7.x = p.y))
             AND NOT EXISTS (SELECT 1 FROM a s8 WHERE s8.y = p.y + 5)",
            one.clone(),
        ),
        ("SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE a.y IN (SELECT x FROM c))", one.clone()),
    ] {
        assert_eq!(rows(&mut s, query), expected, "{query}");
    }
}
