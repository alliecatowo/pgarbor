//! Two relations of one name from two schemas, written without an alias, stand side by side in a FROM list
//! (PostgreSQL `checkNameSpaceConflicts`). Answers are PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn relations_of_one_name_are_told_apart_by_their_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for statement in [
        "CREATE TABLE t (n int, m int)",
        "INSERT INTO t VALUES (1,2),(2,3),(3,1)",
        "CREATE SCHEMA s2",
        "CREATE TABLE s2.t (n int, k text)",
        "INSERT INTO s2.t VALUES (1,'a'),(3,'c')",
        "CREATE VIEW v AS SELECT * FROM t WHERE n > 0",
        "CREATE VIEW w AS SELECT public.t.n, s2.t.k FROM public.t JOIN s2.t ON public.t.n = s2.t.n",
        "CREATE VIEW c AS WITH t AS (SELECT 100 AS n) SELECT t.n, p.n AS m FROM t, public.t p",
    ] {
        execute(&mut s, statement);
    }
    let answers = |s: &mut pgarbor::Session, sql: &str, expected: &str| assert_eq!(seen(s, sql), expected, "{sql}");
    let cases = [
        ("SELECT count(*) FROM t, s2.t", "6"),
        ("SELECT public.t.m, s2.t.k FROM t JOIN s2.t ON public.t.n = s2.t.n ORDER BY 1", "1|c; 2|a"),
        ("SELECT t.n FROM t, s2.t", "42P09 table reference \"t\" is ambiguous"),
        ("SELECT t FROM t, s2.t", "42P09 table reference \"t\" is ambiguous"),
        ("SELECT 1 FROM t, public.t", "42712 table name \"t\" specified more than once"),
        ("SELECT 1 FROM t, s2.t t", "42712 table name \"t\" specified more than once"),
        ("UPDATE public.t AS t SET m = 1 FROM s2.t", "42712 table name \"t\" specified more than once"),
        ("SELECT public.t.n FROM t x", "42P01 invalid reference to FROM-clause entry for table \"t\""),
        ("SELECT s9.t.n FROM t, s2.t", "42P01 invalid reference to FROM-clause entry for table \"t\""),
        (
            "UPDATE v AS v SET m = 1 FROM s2.t WHERE public.v.n = s2.t.n",
            "42P01 invalid reference to FROM-clause entry for table \"v\"",
        ),
        ("SELECT * FROM w ORDER BY 1", "1|a; 3|c"),
        // The WITH query is called `t`, so the stored text names the table's schema.
        ("SELECT * FROM c ORDER BY 2", "100|1; 100|2; 100|3"),
        ("UPDATE t SET m = 0 FROM s2.t WHERE public.t.n = s2.t.n RETURNING public.t.n, s2.t.k, old.m, new.m", "1|a|2|0; 3|c|1|0"),
        ("DELETE FROM t USING s2.t WHERE public.t.n = s2.t.n AND s2.t.k = 'c' RETURNING public.t.*", "3|0"),
    ];
    for (sql, expected) in cases {
        answers(&mut s, sql, expected);
    }
}
