//! The CONTEXT of an error raised while a loop plans what EXPLAIN explains (expected lines from PostgreSQL 18.7).
use pgarbor::Database;

use crate::support::{execute, session};

#[test]
fn a_loop_over_explain_adds_no_statement_line() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE z AS SELECT 1/0");
    for query in [
        "explain (costs off) execute z",
        "explain (costs off) select 1/0",
        "execute 'explain (costs off) execute z'",
    ] {
        let sql = format!("do $$ declare r record; begin for r in {query} loop end loop; end $$");
        let e = s.simple_query(&sql).expect_err(&sql);
        let at = if query.starts_with("execute") { "EXECUTE statement" } else { "SELECT rows" };
        let context = format!("PL/pgSQL function inline_code_block line 1 at FOR over {at}");
        assert_eq!((e.message.as_str(), e.context.clone()), ("division by zero", Some(context)), "{sql}");
    }
    // A plain EXPLAIN statement has the line.
    let e = s.simple_query("do $$ begin explain (costs off) execute z; end $$").expect_err("plain");
    assert_eq!(
        e.context.as_deref(),
        Some("SQL statement \"explain (costs off) execute z\"\nPL/pgSQL function inline_code_block line 1 at SQL statement")
    );
}
