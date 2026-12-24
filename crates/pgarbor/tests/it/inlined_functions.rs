//! SQL functions whose body takes the place of a call. Plans and errors are recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const SETUP: &str = "
    CREATE TABLE it(a int PRIMARY KEY, b int, t text);
    INSERT INTO it SELECT g, g, 'x' FROM generate_series(1, 20) g;
    CREATE FUNCTION i1(int) RETURNS int LANGUAGE sql AS 'select $1 + 1';
    CREATE FUNCTION i2(int) RETURNS int LANGUAGE sql STABLE AS 'select $1 + $1';
    CREATE FUNCTION i3(int) RETURNS int LANGUAGE sql STRICT AS 'select coalesce($1, 0)';
    CREATE FUNCTION i4(int) RETURNS int LANGUAGE sql STRICT AS 'select $1 * 2';
    CREATE FUNCTION i5(int, int) RETURNS int LANGUAGE sql STRICT AS 'select $1';
    CREATE FUNCTION i6(x int) RETURNS boolean LANGUAGE sql AS 'select x is distinct from 1';
    CREATE FUNCTION i7(int) RETURNS int LANGUAGE sql AS 'select a from it where a = $1';
    CREATE FUNCTION i8(int) RETURNS int LANGUAGE sql AS 'select (select $1)';
    CREATE FUNCTION i9(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select $1 + 1';
    CREATE FUNCTION i10(int) RETURNS int LANGUAGE sql STABLE AS 'select $1 + (random()*10)::int';
    CREATE FUNCTION i12(int) RETURNS int LANGUAGE sql AS 'select i12($1)';
    CREATE FUNCTION i13(int) RETURNS int LANGUAGE sql AS 'select i1(i4($1))';
    CREATE FUNCTION i14(int) RETURNS int LANGUAGE sql SECURITY DEFINER AS 'select $1';
    CREATE FUNCTION i15(int) RETURNS int LANGUAGE sql SET search_path = public AS 'select $1';
    CREATE FUNCTION i16(anyelement) RETURNS anyelement LANGUAGE sql AS 'select $1';
    CREATE FUNCTION i17(int) RETURNS int LANGUAGE sql RETURN $1 + 5;
    CREATE FUNCTION i18(int) RETURNS int LANGUAGE sql AS 'values ($1)';
    CREATE FUNCTION i19(int) RETURNS int LANGUAGE sql AS 'select $1 limit 1';
    CREATE FUNCTION i20(int) RETURNS int LANGUAGE sql AS 'select 1/0 + $1';
    CREATE FUNCTION e8(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select 1/$1';
";

fn setup(db: &Database) -> Session {
    let mut s = session(db, "main");
    s.simple_query(SETUP).expect("setup");
    s
}

fn plan(s: &mut Session, options: &str, sql: &str) -> Vec<String> {
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    rows(s, &format!("EXPLAIN ({options}COSTS OFF) {sql}")).into_iter().map(text).collect()
}

#[test]
fn a_call_is_replaced_by_the_body() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    let outputs = [
        (
            "i1(a), i2(a), i3(a), i4(a), i5(a, b), i6(a), i7(a), i8(a), i9(a)",
            "(a + 1), (a + a), i3(a), (a * 2), i5(a, b), (a IS DISTINCT FROM 1), i7(a), i8(a), (a + 1)",
        ),
        (
            "i10(a), i12(a), i13(a), i14(a), i15(a), i16(a), i16(t), i17(a), i18(a), i19(a)",
            "i10(a), i12(a), ((a * 2) + 1), i14(a), i15(a), a, t, (a + 5), i18(a), i19(a)",
        ),
        ("i1((random()*5)::int)", "(((random() * '5'::double precision))::integer + 1)"),
        // An argument used twice must be cheap and not volatile.
        ("i2(length(t)), i2(a*a)", "(length(t) + length(t)), ((a * a) + (a * a))"),
        ("i2((random()*5)::int)", "i2(((random() * '5'::double precision))::integer)"),
        (
            "i2(a+a+a+a+a+a+a+a+a+a+a+a)",
            "i2((((((((((((a + a) + a) + a) + a) + a) + a) + a) + a) + a) + a) + a))",
        ),
    ];
    for (list, expected) in outputs {
        let lines = plan(&mut s, "VERBOSE, ", &format!("SELECT {list} FROM it"));
        assert_eq!(lines[1], format!("  Output: {expected}"), "{list}");
    }
    let constants = "SELECT i1(1), i2(1), i3(null), i4(null), i9(1), i6(1), i5(1, null)";
    assert_eq!(
        plan(&mut s, "VERBOSE, ", constants),
        ["Result", "  Output: 2, 2, NULL::integer, NULL::integer, 2, false, NULL::integer"]
    );
}

#[test]
fn the_body_can_use_an_index() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    s.simple_query("CREATE INDEX it_i9_idx ON it (i9(b)); SET enable_seqscan = off; SET enable_bitmapscan = off").expect("index");
    let expected = ["Index Scan using it_i9_idx on it", "  Index Cond: ((b + 1) = 3)"];
    assert_eq!(plan(&mut s, "", "SELECT * FROM it WHERE i9(b) = 3"), expected);
    assert_eq!(plan(&mut s, "", "SELECT * FROM it WHERE b + 1 = 3"), expected);
    assert_eq!(rows(&mut s, "SELECT a FROM it WHERE i9(b) = 3"), [[Datum::Int4(2)]]);
}

#[test]
fn an_error_says_where_the_body_was_looked_at() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    s.simple_query(
        "SET check_function_bodies = off;
         CREATE FUNCTION e1() RETURNS int LANGUAGE sql AS 'insert into nope values (1) returning 1';
         CREATE FUNCTION e3(int) RETURNS int LANGUAGE sql AS 'values (nope)';
         CREATE FUNCTION e7(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select nope'",
    )
    .expect("functions");
    for (sql, message, context) in [
        ("SELECT i20(a) FROM it", "division by zero", Some("SQL function \"i20\" during inlining")),
        ("SELECT e8(0)", "division by zero", Some("SQL function \"e8\" statement 1")),
        ("SELECT e8(a * 0) FROM it", "division by zero", None),
        ("SELECT e1()", "relation \"nope\" does not exist", Some("SQL function \"e1\" during inlining")),
        ("SELECT e3(1)", "column \"nope\" does not exist", Some("SQL function \"e3\" during inlining")),
        ("SELECT e7(1)", "column \"nope\" does not exist", Some("SQL function \"e7\" statement 1")),
        ("SELECT e7(a) FROM it", "column \"nope\" does not exist", Some("SQL function \"e7\" during inlining")),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.context.as_deref()), (message, context), "{sql}");
    }
}

#[test]
fn a_kept_plan_follows_a_new_body_and_a_lost_privilege() {
    let db = Database::in_memory().expect("create");
    let mut s = setup(&db);
    s.simple_query("SET plan_cache_mode = force_generic_plan; PREPARE q AS SELECT i1(a) FROM it WHERE a = 1").expect("prepare");
    assert_eq!(rows(&mut s, "EXECUTE q"), [[Datum::Int4(2)]]);
    s.simple_query("CREATE OR REPLACE FUNCTION i1(int) RETURNS int LANGUAGE sql AS 'select $1 + 10'").expect("replace");
    assert_eq!(rows(&mut s, "EXECUTE q"), [[Datum::Int4(11)]]);
    s.simple_query("REVOKE EXECUTE ON FUNCTION i1 FROM public; CREATE ROLE reader; GRANT SELECT ON it TO reader").expect("revoke");
    s.simple_query("SET ROLE reader").expect("role");
    let e = s.simple_query("SELECT i1(a) FROM it").expect_err("no EXECUTE");
    assert_eq!(e.message, "permission denied for function i1");
}

const RANGE_SETUP: &str = "
    CREATE TABLE fi(a int PRIMARY KEY, t text) WITH (autovacuum_enabled = off);
    INSERT INTO fi SELECT g, 'v' || g FROM generate_series(1, 1000) g;
    ANALYZE fi;
    CREATE FUNCTION f1() RETURNS SETOF fi LANGUAGE sql STABLE AS 'select * from fi where a > 990';
    CREATE FUNCTION f2(int) RETURNS SETOF fi LANGUAGE sql STABLE AS 'select * from fi where a = $1';
    CREATE FUNCTION f3(int) RETURNS TABLE(k int, v text) LANGUAGE sql STABLE AS 'select a, t from fi where a > $1 order by a limit 2';
    CREATE FUNCTION f4(int) RETURNS SETOF int LANGUAGE sql AS 'select a from fi where a = $1';
    CREATE FUNCTION f5(int) RETURNS SETOF int LANGUAGE sql STABLE STRICT AS 'select a from fi where a = $1';
    CREATE FUNCTION f6(int) RETURNS int LANGUAGE sql STABLE AS 'select a from fi where a = $1';
    CREATE FUNCTION f7(p int, OUT k int, OUT v text) RETURNS SETOF record LANGUAGE sql STABLE AS 'select a, t from fi where a = p';
    CREATE FUNCTION f8(int) RETURNS SETOF bigint LANGUAGE sql STABLE AS 'select a from fi where t = ''v'' || $1';
    CREATE FUNCTION f10(int) RETURNS SETOF record LANGUAGE sql STABLE AS 'select a, t from fi where a = $1';
    CREATE FUNCTION f11() RETURNS SETOF fi LANGUAGE sql STABLE AS 'select fi from fi where a = 1';
    CREATE FUNCTION f12(int) RETURNS SETOF fi LANGUAGE sql STABLE SECURITY DEFINER AS 'select * from fi where a = $1';
    CREATE FUNCTION f13(int) RETURNS SETOF fi LANGUAGE sql STABLE SET work_mem = '1MB' AS 'select * from fi where a = $1';
    CREATE FUNCTION f15(anyelement) RETURNS SETOF anyelement LANGUAGE sql STABLE AS 'select $1';
    CREATE FUNCTION f16(int) RETURNS SETOF int LANGUAGE sql STABLE AS 'select a from fi where a in (select x.a from fi x where x.a = $1)';
    SET check_function_bodies = off;
    CREATE FUNCTION f18(int) RETURNS SETOF int LANGUAGE sql STABLE AS 'select nope from fi';
";

#[test]
fn a_call_in_from_is_replaced_by_the_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(RANGE_SETUP).expect("setup");
    let scan = |cond: &str| vec!["Index Scan using fi_pkey on fi".to_string(), format!("  Index Cond: {cond}")];
    for sql in ["f2(3) q", "f7(3) z", "f10(3) z(a int, b text)", "f10(3) z(a bigint, b text)"] {
        assert_eq!(plan(&mut s, "", &format!("SELECT * FROM {sql}")), scan("(a = 3)"), "{sql}");
    }
    let mut expected = scan("(a > 990)");
    assert_eq!(plan(&mut s, "", "SELECT * FROM f1()"), expected);
    expected.push("  Filter: (t = 'x'::text)".to_string());
    assert_eq!(plan(&mut s, "", "SELECT * FROM f1() s WHERE s.t = 'x'"), expected);
    assert_eq!(plan(&mut s, "", "SELECT * FROM f15('a'::text)"), ["Result"]);

    // Volatile, strict, one row, a whole row as one column, SECURITY DEFINER, SET, a volatile argument.
    for (sql, name) in [
        ("f4(1)", "f4"),
        ("f5(1)", "f5"),
        ("f6(1)", "f6"),
        ("f11()", "f11"),
        ("f12(1)", "f12"),
        ("f13(1)", "f13"),
        ("f2((random() * 5)::int) q", "f2 q"),
        ("f7(1) WITH ORDINALITY", "f7"),
        ("ROWS FROM (f7(1), f8(2))", "f7"),
    ] {
        assert_eq!(plan(&mut s, "", &format!("SELECT * FROM {sql}"))[0], format!("Function Scan on {name}"), "{sql}");
    }

    let text = |t: &str| Datum::text(t.to_string());
    let lateral = "SELECT fi.a, q.t FROM fi, f2(fi.a + 1) q WHERE fi.a < 3 ORDER BY 1";
    assert!(plan(&mut s, "", lateral).iter().all(|l| !l.contains("Function Scan")));
    assert_eq!(rows(&mut s, lateral), [[Datum::Int4(1), text("v2")], [Datum::Int4(2), text("v3")]]);
    let nested = "SELECT (SELECT count(*) FROM f3(fi.a) WHERE k > fi.a) FROM fi WHERE a IN (1, 999, 1000) ORDER BY a";
    assert_eq!(rows(&mut s, nested), [[Datum::Int8(2)], [Datum::Int8(1)], [Datum::Int8(0)]]);
    assert_eq!(rows(&mut s, "SELECT * FROM f3(5)"), [[Datum::Int4(6), text("v6")], [Datum::Int4(7), text("v7")]]);
    assert_eq!(rows(&mut s, "SELECT * FROM f8(4)"), [[Datum::Int8(4)]]);
    assert_eq!(rows(&mut s, "SELECT * FROM f16(4)"), [[Datum::Int4(4)]]);

    let e = s.simple_query("SELECT * FROM f18(1)").expect_err("no such column");
    let context = Some("SQL function \"f18\" during inlining");
    assert_eq!((e.message.as_str(), e.context.as_deref()), ("column \"nope\" does not exist", context));
}

#[test]
fn a_kept_plan_follows_a_new_query_in_from() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(RANGE_SETUP).expect("setup");
    s.simple_query("SET plan_cache_mode = force_generic_plan; PREPARE q(int) AS SELECT a FROM f2($1)").expect("prepare");
    assert_eq!(rows(&mut s, "EXECUTE q(3)"), [[Datum::Int4(3)]]);
    s.simple_query("CREATE OR REPLACE FUNCTION f2(int) RETURNS SETOF fi LANGUAGE sql STABLE AS 'select * from fi where a = $1 + 1'")
        .expect("replace");
    assert_eq!(rows(&mut s, "EXECUTE q(3)"), [[Datum::Int4(4)]]);
}

#[test]
fn a_built_in_function_written_in_sql_is_replaced_too() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE bt(a int, n numeric, t text, d date, ts timestamp, tz timestamptz, i interval, b bytea, tm time);
         INSERT INTO bt VALUES (3, 2.5, 'x', '2020-02-03', '2020-02-03 10:00', '2020-02-03 10:00', '1 day', 'abc', '10:00');
         CREATE INDEX bt_i ON bt (round(n))",
    )
    .expect("setup");
    let outputs = [
        ("t || a, a || t, t || n, t || 5, 5 || t", "(t || (a)::text), ((a)::text || t), (t || (n)::text), (t || '5'::text), ('5'::text || t)"),
        ("round(n), trunc(n), log(n)", "round(n, 0), trunc(n, 0), log('10'::numeric, n)"),
        ("lpad(t, 5), rpad(t, 5)", "lpad(t, 5, ' '::text), rpad(t, 5, ' '::text)"),
        ("bit_length(t), bit_length(b)", "(octet_length(t) * 8), (octet_length(b) * 8)"),
        ("date_part('year', d)", "date_part('year'::text, (d)::timestamp without time zone)"),
        (
            "age(ts), age(tz)",
            "age((CURRENT_DATE)::timestamp without time zone, ts), age((CURRENT_DATE)::timestamp with time zone, tz)",
        ),
        ("i + d, i + ts, i + tz, a + d, tm + d, i + tm", "(d + i), (ts + i), (tz + i), (d + a), (d + tm), (tm + i)"),
        ("quote_literal(a), quote_nullable(n)", "quote_literal((a)::text), quote_nullable((n)::text)"),
        ("pg_relation_size('bt')", "pg_relation_size('bt'::regclass, 'main'::text)"),
        ("lpad('a', 5), t || NULL::int, round(NULL::numeric)", "'    a'::text, NULL::text, NULL::numeric"),
        ("round(random()::numeric)", "round((random())::numeric, 0)"),
    ];
    for (list, expected) in outputs {
        let lines = plan(&mut s, "VERBOSE, ", &format!("SELECT {list} FROM bt"));
        assert_eq!(lines[1], format!("  Output: {expected}"), "{list}");
    }
    let text = |t: &str| Datum::text(t.to_string());
    assert_eq!(
        rows(&mut s, "SELECT t || a, lpad(t, 3), round(n)::text, bit_length(b), (i + d)::text, a + d = '2020-02-06' FROM bt"),
        [[text("x3"), text("  x"), text("3"), Datum::Int4(24), text("2020-02-04 00:00:00"), Datum::Bool(true)]]
    );
    s.simple_query("SET enable_seqscan = off; SET enable_bitmapscan = off").expect("set");
    for cond in ["round(n) = 3", "round(n, 0) = 3"] {
        let lines = plan(&mut s, "", &format!("SELECT a FROM bt WHERE {cond}"));
        assert_eq!(lines, ["Index Scan using bt_i on bt", "  Index Cond: (round(n, 0) = '3'::numeric)"], "{cond}");
    }
}

#[test]
fn a_body_compares_with_the_collation_of_the_call() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
         CREATE TABLE ct(t text COLLATE ci, u text);
         INSERT INTO ct VALUES ('Abc', 'abc'), ('b', 'B');
         CREATE FUNCTION eq(text, text) RETURNS bool LANGUAGE sql AS 'select $1 = $2';
         CREATE FUNCTION eqv(text, text) RETURNS bool LANGUAGE sql AS 'select $1 = $2 limit 1';
         CREATE FUNCTION ap(text) RETURNS text LANGUAGE sql AS $$select $1 || 'x'$$;
         CREATE FUNCTION idt(text) RETURNS text LANGUAGE sql AS 'select $1';
         CREATE FUNCTION cnt(text) RETURNS bigint LANGUAGE sql AS 'select count(*) from ct where u = $1'",
    )
    .expect("setup");
    let query = "SELECT eq(t, 'ABC'), eq(u, 'ABC'), eqv(t, 'ABC'), eqv(u, 'ABC'), eq(u, 'ABC' COLLATE ci), ap(t) = 'ABCX',
                        ap(u) = 'ABCX', idt(t) = 'ABC', cnt(t) FROM ct WHERE u = 'abc'";
    let expected = [true, false, true, false, true, true, false, true].map(Datum::Bool);
    let [row] = &rows(&mut s, query)[..] else { panic!("one row") };
    assert_eq!(row[..8], expected);
    assert_eq!(row[8], Datum::Int8(1));
    assert_eq!(
        plan(&mut s, "VERBOSE, ", "SELECT eq(t, 'ABC'), eqv(t, 'ABC'), ap(t) = 'ABCX', ap(u) = 'ABCX', idt(t) FROM ct")[1],
        "  Output: (t = 'ABC'::text), eqv(t, 'ABC'::text), ((t || 'x'::text) = 'ABCX'::text), ((u || 'x'::text) = 'ABCX'::text), t"
    );
}

#[test]
fn void_and_record_results_are_not_refused_as_pseudo_types() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION v1() RETURNS void LANGUAGE sql AS 'SELECT pg_sleep(0)'",
        "CREATE FUNCTION v2(k int) RETURNS void LANGUAGE sql AS 'SELECT pg_advisory_xact_lock(k)'",
        "CREATE FUNCTION r1() RETURNS record LANGUAGE sql AS 'SELECT 1, 2'",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT v1()").len(), 1);
    assert_eq!(rows(&mut s, "SELECT v2(1)").len(), 1);
    assert_eq!(rows(&mut s, "SELECT r1()::text"), vec![vec![Datum::Text("(1,2)".into())]]);
}

#[test]
fn a_composite_result_takes_the_type_modifiers_of_its_fields() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE ct AS (a numeric(4,2), b varchar(2))");
    for (name, rest) in [
        ("s", "STABLE AS $$ SELECT 1.234::numeric, 'ab'::varchar $$"),
        ("v", "VOLATILE AS $$ SELECT 1.234::numeric, 'ab'::varchar $$"),
        ("c", "STABLE AS $$ SELECT 1.234::numeric(10,3), 'ab'::varchar(9) $$"),
        ("o", "STABLE AS $$ SELECT 1.234::numeric, 'ab'::varchar ORDER BY 1 $$"),
    ] {
        execute(&mut s, &format!("CREATE FUNCTION {name}() RETURNS SETOF ct LANGUAGE sql {rest}"));
        assert_eq!(seen(&mut s, &format!("SELECT a::text, b FROM {name}()")), "1.23|ab", "{name}");
    }
    execute(&mut s, "CREATE FUNCTION long() RETURNS SETOF ct LANGUAGE sql STABLE AS $$ SELECT 1.0, 'abcd'::varchar $$");
    assert_eq!(seen(&mut s, "SELECT * FROM long()"), "22001 value too long for type character varying(2)");
}
