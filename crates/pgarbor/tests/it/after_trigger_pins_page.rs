//! An AFTER ROW trigger keeps its row's page pinned, so its updates do not prune that page
//! (PG `AfterTriggerExecute`, `heap_page_prune_opt`).
use crate::support::{execute, seen, session};
use pgarbor::Database;

#[test]
fn a_trigger_does_not_reuse_slots_on_the_page_of_its_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, mark int DEFAULT 0, filler text)");
    execute(&mut s, "INSERT INTO p SELECT g, 0, repeat('x', 100) FROM generate_series(1, 40) g");
    execute(&mut s, "UPDATE p SET mark = 1 WHERE a <= 10");
    execute(&mut s, "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS 'begin update p set mark = mark + 1 where a <= 5; return null; end'");
    execute(&mut s, "CREATE TRIGGER bump AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION bump()");
    execute(&mut s, "INSERT INTO p SELECT g, 0, repeat('x', 100) FROM generate_series(41, 46) g");
    // As PostgreSQL 18.7 places them.
    assert_eq!(
        seen(&mut s, "SELECT string_agg(ctid::text, ' ' ORDER BY a) FROM p WHERE a <= 5"),
        "(1,24) (1,25) (1,26) (1,27) (1,28)"
    );
}
