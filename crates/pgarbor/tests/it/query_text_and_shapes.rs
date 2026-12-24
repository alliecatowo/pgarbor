//! View definitions and a few query shapes, with the text PostgreSQL 18.6 prints.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Datum, Session};

fn definition(s: &mut Session, query: &str) -> String {
    execute(s, "DROP VIEW IF EXISTS v");
    execute(s, &format!("CREATE VIEW v AS {query}"));
    match rows(s, "SELECT pg_get_viewdef('v')").into_iter().flatten().next() {
        Some(Datum::Text(text)) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        other => panic!("no definition: {other:?}"),
    }
}

#[test]
fn view_definitions_keep_the_written_shape() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "CREATE TABLE u(a int)");
    for (query, printed) in [
        ("SELECT a FROM t FULL JOIN u USING (a)", "SELECT a FROM (t FULL JOIN u USING (a));"),
        ("SELECT count(*) OVER (w ORDER BY a) AS n FROM t WINDOW w AS ()", "SELECT count(*) OVER (w ORDER BY a) AS n FROM t WINDOW w AS ();"),
        ("SELECT a FROM t GROUP BY GROUPING SETS (ROLLUP (a), ())", "SELECT a FROM t GROUP BY GROUPING SETS (ROLLUP(a), ());"),
        ("SELECT a FROM t WHERE a IN (VALUES (1))", "SELECT a FROM t WHERE (a IN ( VALUES (1)));"),
    ] {
        assert_eq!(definition(s, query), printed, "{query}");
    }
}

/// A merged column of a FULL join is a COALESCE, so PostgreSQL names the other inputs apart (`s s(id_1)`)
/// and prints the bare name; the view must re-bind to the same columns it was written with.
#[test]
fn a_full_join_merged_column_is_printed_bare_and_the_other_input_is_renamed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    for table in ["l", "r", "s"] {
        execute(s, &format!("CREATE TABLE {table}(id int)"));
    }
    assert_eq!(
        definition(s, "SELECT u.id FROM l FULL JOIN r USING (id) AS u CROSS JOIN s"),
        "SELECT id FROM ((l FULL JOIN r USING (id) AS u) CROSS JOIN s s(id_1));",
    );
    execute(s, "SELECT * FROM v");
}

/// The COALESCE an inner FULL join merges is hidden by the outer join's USING, so the printed
/// expression keeps its inputs; a bare `id` would bind to the outer merged column.
#[test]
fn an_inner_merged_expression_is_not_printed_as_a_bare_outer_merged_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    for table in ["l", "r", "s"] {
        execute(s, &format!("CREATE TABLE {table}(id int)"));
    }
    assert_eq!(
        definition(s, "SELECT coalesce(l.id, r.id) AS original_id FROM (l FULL JOIN r USING (id)) FULL JOIN s USING (id)"),
        "SELECT COALESCE(l.id, r.id) AS original_id FROM ((l FULL JOIN r USING (id)) FULL JOIN s USING (id));",
    );
    execute(s, "SELECT * FROM v");
}

#[test]
fn distinct_on_picks_rows_before_unsorted_functions_expand() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (0), (1), (1)");
    assert_eq!(rows(s, "SELECT DISTINCT ON (a) generate_series(1, 2), a FROM t ORDER BY a").len(), 4);
    assert_eq!(rows(s, "SELECT DISTINCT ON (a) generate_series(1, 2), a FROM t").len(), 2);
    assert_eq!(rows(s, "TABLE ONLY t").len(), 3);
}
