//! `pg_get_viewdef(rel, true)` and `pg_get_viewdef(rel, wrap_column)`. Expected text is PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE nums (n int4, label text, arr int4[], v varchar(5), b bool)");
    (db, s)
}

fn definition(s: &mut Session, query: &str, second_arg: &str) -> String {
    execute(s, &format!("CREATE OR REPLACE VIEW d AS {query}"));
    let out = rows(s, &format!("SELECT pg_get_viewdef('d'::regclass, {second_arg})"));
    execute(s, "DROP VIEW d");
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("not a definition: {other:?}"),
    }
}

/// The single target expression of `SELECT expr AS x FROM nums`, pretty-printed.
fn pretty(s: &mut Session, expr: &str) -> String {
    let text = definition(s, &format!("SELECT {expr} AS x FROM nums"), "true");
    text.trim_start_matches(" SELECT ").trim_end_matches(" AS x\n   FROM nums;").to_string()
}

#[test]
fn only_parentheses_that_change_the_meaning_stay() {
    let (_db, mut s) = setup();
    for (expr, want) in [
        ("(n + 1) * 2", "(n + 1) * 2"),
        ("(n * 2) + 1", "n * 2 + 1"),
        ("n - (n - 1)", "n - (n - 1)"),
        ("(n - n) - 1", "n - n - 1"),
        ("n << (1 + 1)", "n << (1 + 1)"),
        ("-(-n)", "- (- n)"),
        ("(n > 1) IS TRUE", "(n > 1) IS TRUE"),
        ("NOT (n IS NULL)", "NOT n IS NULL"),
        ("NOT (NOT b)", "NOT (NOT b)"),
        ("(b AND b) OR b", "b AND b OR b"),
        ("(b OR b) AND b", "(b OR b) AND b"),
        ("n = ANY (arr)", "n = ANY (arr)"),
        ("NOT (n = ANY (arr))", "NOT (n = ANY (arr))"),
        ("n IS NOT DISTINCT FROM 1", "NOT n IS DISTINCT FROM 1"),
        ("arr[n + 1]", "arr[n + 1]"),
        ("(n + 1)::bigint", "(n + 1)::bigint"),
        ("(label || 'a')::varchar(3)", "((label || 'a'::text))::character varying(3)"),
        ("(label || 'a')::varchar", "(label || 'a'::text)::character varying"),
        ("v || 'z'", "v::text || 'z'::text"),
        ("NOT EXISTS (SELECT 1)", "NOT (EXISTS ( SELECT 1))"),
        ("n + 1 IN (SELECT 1)", "((n + 1) IN ( SELECT 1))"),
    ] {
        assert_eq!(pretty(&mut s, expr), want, "{expr}");
    }
}

#[test]
fn joins_and_keys() {
    let (_db, mut s) = setup();
    assert_eq!(
        definition(
            &mut s,
            "SELECT a.n + b.n AS x FROM nums a JOIN nums b ON a.n = b.n LEFT JOIN (nums c JOIN nums d ON c.n = d.n) \
             ON c.n = a.n GROUP BY a.n + b.n ORDER BY a.n + b.n LIMIT 1 + 1",
            "true"
        ),
        " SELECT a.n + b.n AS x\n   FROM nums a\n     JOIN nums b ON a.n = b.n\n     LEFT JOIN (nums c\n     \
         JOIN nums d ON c.n = d.n) ON c.n = a.n\n  GROUP BY (a.n + b.n)\n  ORDER BY (a.n + b.n)\n LIMIT (1 + 1);"
    );
}

#[test]
fn wrap_column_fills_lines() {
    let (_db, mut s) = setup();
    let query = "SELECT n, label, n + 1 AS x, arr FROM nums";
    assert_eq!(definition(&mut s, query, "20"), " SELECT n, label,\n    n + 1 AS x, arr\n   FROM nums;");
    assert_eq!(definition(&mut s, query, "0"), " SELECT n,\n    label,\n    n + 1 AS x,\n    arr\n   FROM nums;");
    assert_eq!(definition(&mut s, query, "1000"), " SELECT n, label, n + 1 AS x, arr\n   FROM nums;");
}

#[test]
fn a_qualified_operator_is_not_arithmetic() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE SCHEMA ops");
    execute(&mut s, "CREATE OPERATOR ops.* (leftarg = int4, rightarg = int4, function = int4pl)");
    for expr in [
        "(n OPERATOR(ops.*) n) + n",
        "n OPERATOR(ops.*) (n + n)",
        "(n + n) OPERATOR(ops.*) n",
        "(n * n) OPERATOR(ops.*) n",
        "(n OPERATOR(ops.*) n) OPERATOR(ops.*) n",
    ] {
        assert_eq!(pretty(&mut s, expr), expr);
    }
}

#[test]
fn definition_is_qualified_for_the_search_path_of_the_reader() {
    let (_db, mut s) = setup();
    execute(&mut s, "SET search_path = ''");
    execute(&mut s, "CREATE VIEW public.seen AS SELECT b FROM public.nums");
    let read = "SELECT pg_catalog.pg_get_viewdef('public.seen')";
    assert_eq!(rows(&mut s, read), vec![vec![Datum::Text(" SELECT b\n   FROM public.nums;".into())]]);
    execute(&mut s, "SET search_path = public");
    assert_eq!(rows(&mut s, read), vec![vec![Datum::Text(" SELECT b\n   FROM nums;".into())]]);
}
