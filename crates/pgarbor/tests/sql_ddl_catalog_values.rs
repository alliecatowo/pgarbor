//! Catalog values and deparsed text after DDL. Expectations come from PostgreSQL 18.6.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

#[test]
fn like_copies_statistics_and_exclusion_constraints_and_replace_view_resets_options() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int, EXCLUDE USING btree (a WITH =))");
    execute(&mut s, "CREATE STATISTICS s ON a, b FROM t");
    execute(&mut s, "CREATE TABLE l (LIKE t INCLUDING ALL)");
    assert_eq!(
        rows(&mut s, "SELECT stxname::text FROM pg_statistic_ext ORDER BY 1"),
        vec![vec![text("l_a_b_stat")], vec![text("s")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'l'::regclass AND contype = 'x'"),
        vec![vec![text("l_a_excl")]]
    );

    execute(&mut s, "CREATE VIEW v WITH (security_invoker = true) AS SELECT 1 a");
    execute(&mut s, "CREATE OR REPLACE VIEW v AS SELECT 1 a");
    assert_eq!(rows(&mut s, "SELECT reloptions IS NULL FROM pg_class WHERE oid = 'v'::regclass"), vec![vec![
        Datum::Bool(true)
    ]]);
}
