//! Review findings of pull request 214: stored expressions read under another DateStyle, self-join elimination under a
//! collation, and a filter on GROUPING(). The values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions};
use support::{execute, seen, session};

#[test]
fn stored_default_check_and_view_keep_their_values_under_another_datestyle_and_after_reopen() {
    // Written under SQL, DMY, the default 2025-01-02 is stored as that date, not as the text '02/01/2025' that the
    // session prints it in. Read under SQL, MDY it is still January 2, also after the file is closed and opened again.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stored.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    {
        let mut s = session(&db, "main");
        execute(
            &mut s,
            "SET datestyle = 'SQL, DMY';
            CREATE TABLE t (id int, d date DEFAULT '2025-01-02'::date, v date, CHECK (v > '2025-01-02'::date), c text);
            CREATE VIEW vw AS SELECT d, d + 1 AS nxt FROM t;
            CREATE INDEX ON t ((d > '2025-01-02'::date));
            SET datestyle = 'SQL, MDY';
            INSERT INTO t(id, v) VALUES (1, '2025-01-15')",
        );
        assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t"), "1|01/02/2025");
        assert_eq!(seen(&mut s, "SELECT d || '|' || nxt FROM vw"), "01/02/2025|01/03/2025");
        assert_eq!(
            seen(&mut s, "INSERT INTO t(id, v) VALUES (2, '2025-01-02')"),
            "23514 new row for relation \"t\" violates check constraint \"t_v_check\""
        );
    }
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET datestyle = 'SQL, MDY'");
    assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t ORDER BY id"), "1|01/02/2025");
    assert_eq!(seen(&mut s, "SELECT d || '|' || nxt FROM vw"), "01/02/2025|01/03/2025");
    execute(&mut s, "SET datestyle = 'SQL, DMY'");
    assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t ORDER BY id"), "1|02/01/2025");
}

#[test]
fn self_join_keeps_rows_that_a_case_insensitive_join_tells_apart_under_the_index_collation() {
    // The unique index compares k under "C", where 'X' and 'x' are different keys, so both rows of b with id 1 and
    // k = 'x' under "C" stay. The join equates a.k and b.k under ci, which calls them equal: a is not the same row.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
        CREATE TABLE sj (id int, k text COLLATE ci);
        CREATE UNIQUE INDEX sj_idx ON sj (id, k COLLATE \"C\");
        INSERT INTO sj VALUES (1, 'X'), (1, 'x')",
    );
    assert_eq!(
        seen(&mut s, "SELECT count(*) FROM sj a JOIN sj b ON a.id = b.id AND a.k = b.k AND b.k = 'x' COLLATE \"C\""),
        "2"
    );
}

#[test]
fn a_filter_on_grouping_in_a_plain_group_by_is_applied_above_the_aggregate() {
    // GROUPING(a) is 0 for every row of a plain GROUP BY, so the filter keeps both groups. It is evaluated by the
    // aggregate, so it cannot move below it.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE gt (a int, b int); INSERT INTO gt VALUES (1, 1), (1, 2), (2, 3)");
    assert_eq!(seen(&mut s, "SELECT * FROM (SELECT a, GROUPING(a) AS g FROM gt GROUP BY a) s WHERE g = 0 ORDER BY a"), "1|0; 2|0");
}

#[test]
fn self_join_keeps_rows_that_a_unique_index_tells_apart_by_another_equality() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    let mut run = |sql: &str| s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    for (name, body) in [
        ("s_lt", "$1 < $2 or ($1 = $2 and scale($1) < scale($2))"),
        ("s_le", "$1 < $2 or ($1 = $2 and scale($1) <= scale($2))"),
        ("s_eq", "$1 = $2 and scale($1) = scale($2)"),
        ("s_ge", "$1 > $2 or ($1 = $2 and scale($1) >= scale($2))"),
        ("s_gt", "$1 > $2 or ($1 = $2 and scale($1) > scale($2))"),
    ] {
        run(&format!("CREATE FUNCTION {name}(numeric, numeric) RETURNS bool LANGUAGE sql IMMUTABLE AS 'select {body}'"));
    }
    run("CREATE FUNCTION s_cmp(numeric, numeric) RETURNS int LANGUAGE sql IMMUTABLE AS 'select case when $1 < $2 then -1 when $1 > $2 then 1 else sign(scale($1) - scale($2))::int end'");
    for (op, name) in [("<<<", "s_lt"), ("<<=", "s_le"), ("===", "s_eq"), (">>=", "s_ge"), (">>>", "s_gt")] {
        run(&format!("CREATE OPERATOR {op} (leftarg = numeric, rightarg = numeric, function = {name})"));
    }
    run("CREATE OPERATOR CLASS s_ops FOR TYPE numeric USING btree AS OPERATOR 1 <<<, OPERATOR 2 <<=, OPERATOR 3 ===, OPERATOR 4 >>=, OPERATOR 5 >>>, FUNCTION 1 s_cmp(numeric, numeric)");
    run("CREATE TABLE r (y numeric NOT NULL)");
    run("CREATE UNIQUE INDEX ON r (y s_ops)");
    run("INSERT INTO r VALUES (1.0), (1.00)");
    // `=` matches both rows with both.
    for (sql, want) in [
        ("SELECT count(*) FROM r a, r b WHERE a.y = b.y", "4"),
        ("SELECT count(*) FROM r a WHERE EXISTS (SELECT 1 FROM r b WHERE b.y = a.y AND b.y::text = '1.00')", "2"),
    ] {
        let out = format!("{:?}", run(sql));
        assert!(out.contains(&format!("Int8({want})")), "{sql}: {out}");
    }
}

#[test]
fn self_join_removal_leaves_an_equality_that_can_fail() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE TYPE rj AS (j json);
         CREATE TYPE ri AS (i int);
         CREATE TABLE c (pj rj, aj json[], pi ri, n int);
         INSERT INTO t VALUES (1);
         INSERT INTO c VALUES (row('{}'), ARRAY['{}'::json], row(1), 1)",
    );
    // Rows and arrays of json compare only when run, and the run fails.
    for column in ["pj", "aj"] {
        let sql = format!("SELECT count(*) FROM t x JOIN t y ON x.id = y.id, c WHERE c.{column} = c.{column}");
        assert_eq!(seen(&mut s, &sql), "42883 could not identify an equality operator for type json", "{sql}");
    }
    let plan = seen(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t x JOIN t y ON x.id = y.id, c WHERE c.pj = c.pj AND c.pi = c.pi AND c.n = c.n");
    for filter in ["(pj = pj)", "(pi IS DISTINCT FROM NULL)", "(n IS NOT NULL)"] {
        assert!(plan.contains(filter), "no {filter} in {plan}");
    }
    // A user's operator answers for itself, strict and merge joinable as it says it is, in any join.
    execute(
        &mut s,
        "CREATE FUNCTION never(int, int) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'select false';
         CREATE OPERATOR === (leftarg = int, rightarg = int, function = never, commutator = ===, merges)",
    );
    for sql in [
        "SELECT count(*) FROM t x, c WHERE c.n === c.n",
        "SELECT count(*) FROM t x JOIN t y ON x.id = y.id, c WHERE c.n === c.n",
    ] {
        assert_eq!(seen(&mut s, sql), "0", "{sql}");
    }
}

#[test]
fn only_the_select_rule_of_a_view_is_named_return() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int); CREATE VIEW v AS SELECT 1 AS a");
    for (relation, rule) in [("t", "ON INSERT TO t DO ALSO NOTHING"), ("v", "ON INSERT TO v DO INSTEAD NOTHING")] {
        let sql = format!("CREATE OR REPLACE RULE \"_RETURN\" AS {rule}");
        let want = format!("42P17 non-view rule for \"{relation}\" must not be named \"_RETURN\"");
        assert_eq!(seen(&mut s, &sql), want, "{sql}");
    }
}

#[test]
fn self_join_removal_merges_volatile_conditions_as_postgresql_does() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE q; CREATE TABLE t (id int PRIMARY KEY); CREATE TABLE u (k int); INSERT INTO t VALUES (1); INSERT INTO u VALUES (1)");
    // PostgreSQL merges equal conditions that need the same tables once one of the pair is gone. Others it runs each.
    const N: &str = "nextval('q') > 0";
    for (from, calls) in [
        ("t a JOIN t b ON a.id = b.id AND {n} JOIN u ON u.k = a.id AND {n}", "2"),
        ("u JOIN (t a JOIN t b ON a.id = b.id AND {n}) ON u.k = a.id AND {n}", "2"),
        ("t a JOIN t b ON a.id = b.id AND {n}, u WHERE {n}", "2"),
        ("t a JOIN t b ON a.id = b.id WHERE {n} AND {n}", "1"),
        ("t a JOIN t b ON a.id = b.id AND {n} WHERE {n}", "1"),
        ("t a JOIN t b ON a.id = b.id JOIN u ON u.k = a.id AND {n} AND {n}", "1"),
        ("t a JOIN u ON u.k = a.id AND {n} JOIN t b ON a.id = b.id AND {n}", "1"),
        ("t a JOIN t b ON a.id = b.id AND nextval('q') > a.id - 100 JOIN u ON u.k = a.id AND nextval('q') > b.id - 100", "1"),
        // No table is removed here.
        ("u, t a WHERE u.k = a.id AND {n} AND {n}", "2"),
        ("u JOIN t a ON u.k = a.id AND nextval('q') > u.k - 9 AND nextval('q') > u.k - 9", "2"),
    ] {
        execute(&mut s, "SELECT setval('q', 1, false)");
        let sql = format!("SELECT count(*) FROM {}", from.replace("{n}", N));
        assert_eq!(seen(&mut s, &sql), "1", "{sql}");
        assert_eq!(seen(&mut s, "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM q"), calls, "{sql}");
    }
}
