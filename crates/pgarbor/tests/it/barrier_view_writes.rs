//! A write through a `security_barrier` view shows no function of the statement a row that the view hides.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The rows `leak` was called with while `sql` ran, `a` of each.
fn leaked(s: &mut Session, sql: &str) -> Vec<i32> {
    let output = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
    let mut seen: Vec<i32> = output
        .iter()
        .flat_map(|o| &o.notices)
        .filter_map(|n| n.message.strip_prefix("leak ").and_then(|a| a.parse().ok()))
        .collect();
    seen.sort_unstable();
    seen
}

#[test]
fn hidden_rows_are_not_shown_to_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(a int, b int)",
        "INSERT INTO t VALUES (1, 1), (-1, -1), (2, -2), (3, 3)",
        "CREATE VIEW plain AS SELECT a, b FROM t WHERE b > 0",
        "CREATE VIEW bar WITH (security_barrier) AS SELECT a, b FROM t WHERE b > 0",
        "CREATE VIEW over AS SELECT a, b FROM bar WHERE a <> 77",
        "CREATE VIEW outer_bar WITH (security_barrier) AS SELECT a, b FROM over WHERE a <> 3",
        // Cheap, so that nothing but the barrier puts it last.
        "CREATE FUNCTION leak(x int) RETURNS bool LANGUAGE plpgsql COST 0.0000001 AS \
         $$ BEGIN RAISE NOTICE 'leak %', x; RETURN true; END $$",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(leaked(&mut s, "UPDATE plain SET a = a WHERE leak(a)"), [-1, 1, 2, 3]);
    assert_eq!(leaked(&mut s, "UPDATE bar SET a = a WHERE leak(a)"), [1, 3]);
    assert_eq!(leaked(&mut s, "UPDATE over SET a = a WHERE leak(a)"), [1, 3]);
    assert_eq!(leaked(&mut s, "UPDATE outer_bar SET a = a WHERE leak(a)"), [1]);
    assert_eq!(leaked(&mut s, "DELETE FROM bar WHERE leak(a) AND b::text = 'x'"), [1, 3]);
    let merge = "MERGE INTO outer_bar USING (VALUES (1)) v(x) ON leak(a) WHEN MATCHED THEN UPDATE SET b = 1";
    assert_eq!(leaked(&mut s, merge), [1]);
}

#[test]
fn explain_names_the_table_as_the_view_does() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE t(a int)", "CREATE VIEW v AS SELECT a AS x FROM t", "CREATE VIEW w AS SELECT a AS x FROM t q"] {
        execute(&mut s, sql);
    }
    for (sql, plan) in [
        ("UPDATE v SET x = 1", ["Update on t", "  ->  Seq Scan on t"]),
        ("DELETE FROM w z", ["Delete on t q", "  ->  Seq Scan on t q"]),
        ("INSERT INTO v VALUES (1)", ["Insert on t", "  ->  Result"]),
    ] {
        let lines: Vec<_> = plan.iter().map(|line| vec![Datum::Text((*line).into())]).collect();
        assert_eq!(rows(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}")), lines, "{sql}");
    }
}
