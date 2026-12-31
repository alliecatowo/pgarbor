use super::*;
use pgarbor::Database;
use crate::support::session;

/// A view condition may read the system columns of the conflicting row.
#[test]
fn on_conflict_through_a_view_over_system_columns() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(k int PRIMARY KEY, secret int)");
    execute(&mut s, "CREATE VIEW x AS SELECT * FROM t WHERE xmin::text <> '0'");
    execute(&mut s, "CREATE VIEW xn AS SELECT * FROM t WHERE tableoid <> 't'::regclass");
    execute(&mut s, "CREATE VIEW xw AS SELECT * FROM t WHERE t IS NOT NULL");
    let upsert = |view: &str, n: i32| {
        format!("INSERT INTO {view} VALUES (5, 1) ON CONFLICT (k) DO UPDATE SET secret = {n} RETURNING *")
    };
    check(
        &mut s,
        &[
            (&upsert("x", 0), "5|1"),
            (&upsert("x", 2), "5|2"),
            (&upsert("xn", 3), "55000 conflicting row is not visible through view \"xn\""),
            (&upsert("xw", 4), "5|4"),
        ],
    );
}

/// The cursors of the call end with it, not others that took one of their names, and no `DECLARE` reads
/// a transition table.
#[test]
fn a_trigger_ends_its_own_cursors_only() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE m(i int)");
    execute(&mut s, "CREATE FUNCTION mk() RETURNS void LANGUAGE plpgsql AS $$ DECLARE c refcursor := 'k3'; BEGIN OPEN c FOR SELECT 42; END $$");
    let body = |body: &str| format!("CREATE OR REPLACE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$");
    execute(&mut s, &body("DECLARE c refcursor := 'k3'; BEGIN OPEN c FOR SELECT * FROM nt; CLOSE c; PERFORM mk(); RETURN NULL; END"));
    execute(&mut s, "CREATE TRIGGER t AFTER INSERT ON m REFERENCING NEW TABLE AS nt FOR EACH STATEMENT EXECUTE FUNCTION tg()");
    execute(&mut s, "BEGIN; INSERT INTO m VALUES (1)");
    check(&mut s, &[("FETCH ALL FROM k3", "42")]);
    execute(&mut s, "ROLLBACK");
    let refused = "XX000 executor could not find named tuplestore \"nt\"";
    for declare in ["DECLARE k2 CURSOR WITH HOLD FOR SELECT * FROM nt", "DECLARE k2 CURSOR FOR SELECT 1 WHERE EXISTS (SELECT FROM nt)"] {
        execute(&mut s, &body(&format!("BEGIN EXECUTE '{declare}'; RETURN NULL; END")));
        check(&mut s, &[("INSERT INTO m VALUES (1)", refused)]);
    }
    execute(&mut s, &body("BEGIN EXECUTE 'DECLARE k2 CURSOR FOR WITH nt AS (SELECT 7) SELECT * FROM nt'; RETURN NULL; END"));
    execute(&mut s, "BEGIN; INSERT INTO m VALUES (1)");
    check(&mut s, &[("FETCH ALL FROM k2", "7")]);
}

/// A field that a SQL-standard function body reads is not dropped from under it.
#[test]
fn a_function_body_depends_on_the_fields_it_reads() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE c7 AS (a int, b int); CREATE FUNCTION f7() RETURNS int LANGUAGE sql RETURN (ROW(1,2)::c7).a");
    execute(&mut s, "CREATE TABLE tt9(a int, b int); CREATE FUNCTION f9(x tt9) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (x).a; END");
    check(
        &mut s,
        &[
            (
                "ALTER TYPE c7 DROP ATTRIBUTE a",
                "2BP01 cannot drop column a of composite type c7 because other objects depend on it",
            ),
            (
                "ALTER TABLE tt9 DROP COLUMN a",
                "2BP01 cannot drop column a of table tt9 because other objects depend on it",
            ),
            ("ALTER TYPE c7 DROP ATTRIBUTE b", ""),
            ("ALTER TABLE tt9 DROP COLUMN b", ""),
        ],
    );
}

/// A string may not outgrow PostgreSQL's limit by the four bytes of its header.
#[test]
fn repeat_stops_at_the_size_limit_of_a_value() {
    let (_db, mut s) = crate::support::open_main();
    check(&mut s, &[("SELECT repeat('x', 1073741820)", "54000 requested length too large")]);
}

/// No extension goes into a temporary schema that the session has not used yet either.
#[test]
fn no_extension_in_a_temporary_schema_without_objects() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET search_path = pg_temp, public");
    let seen = seen(&mut s, "CREATE EXTENSION pg_trgm");
    assert!(seen.starts_with("42939 unacceptable extension schema name \"pg_temp_"), "{seen}");
}

/// The only output parameter of a function, of type record, is its result.
#[test]
fn a_single_out_record_is_the_result() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE FUNCTION o3(OUT r record) LANGUAGE sql AS $$ SELECT ROW(1,2) $$");
    execute(&mut s, "CREATE FUNCTION o20(OUT r record) LANGUAGE sql AS 'SELECT 1'");
    execute(&mut s, "CREATE FUNCTION o6(OUT r record) RETURNS SETOF record LANGUAGE sql AS $$ SELECT ROW(1,2) UNION ALL SELECT ROW(3,4) $$");
    check(
        &mut s,
        &[
            ("SELECT o3()::text", "(1,2)"),
            ("SELECT * FROM o3() AS z(p int, q int)", "1|2"),
            ("SELECT o20()::text", "(1)"),
            ("SELECT * FROM o20() AS z(p int)", "1"),
            ("SELECT o6()::text", "(1,2); (3,4)"),
            ("SELECT * FROM o6() AS z(p int, q int)", "1|2; 3|4"),
        ],
    );
}

/// A field or an element of an expression is an index element only inside parentheses of its own.
#[test]
fn an_index_element_takes_parentheses_around_a_field() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE r AS (a int, b int); CREATE TABLE t(a int, b int, c int[])");
    check(
        &mut s,
        &[
            ("CREATE INDEX ON t ((ROW(a, b)::r).a)", "42601 syntax error at or near \".\""),
            ("CREATE INDEX ON t ((c)[1])", "42601 syntax error at or near \"[\""),
            ("CREATE INDEX ON t (((ROW(a, b)::r).a), (c[1]), abs(a))", ""),
        ],
    );
}

/// A stored `ROW(...)` of a composite type keeps its meaning when the type's attributes change, in a
/// function body as in a view.
#[test]
fn a_stored_row_follows_the_attributes_of_its_type() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE c6 AS (a int, b int); CREATE TYPE c3 AS (a int, b int); CREATE TABLE tt(a int, b int)");
    execute(&mut s, "CREATE TYPE d AS (a int, b int)");
    for (ty, name) in [("c6", "6"), ("c3", "3"), ("tt", "t")] {
        execute(&mut s, &format!("CREATE FUNCTION f{name}() RETURNS int LANGUAGE sql RETURN (ROW(1,2)::{ty}).a"));
        execute(&mut s, &format!("CREATE VIEW v{name} AS SELECT (ROW(1,2)::{ty}).a"));
    }
    execute(&mut s, "CREATE FUNCTION g1() RETURNS d LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT ROW(1,2)::d; END");
    execute(&mut s, "CREATE FUNCTION g2() RETURNS d LANGUAGE sql RETURN ROW(1,2)::d");
    execute(&mut s, "ALTER TYPE c6 DROP ATTRIBUTE b; ALTER TYPE c3 ADD ATTRIBUTE c int; ALTER TABLE tt RENAME COLUMN a TO aa");
    execute(&mut s, "ALTER TYPE d DROP ATTRIBUTE a; ALTER TYPE d ADD ATTRIBUTE c int");
    check(
        &mut s,
        &[
            ("SELECT f6(), f3(), ft()", "1|1|1"),
            ("SELECT * FROM v6, v3, vt", "1|1|1"),
            ("SELECT g1()::text, g2()::text", "(2,)|(2,)"),
            ("SELECT pg_get_viewdef('v6')", " SELECT (ROW(1)::c6).a AS a;"),
            ("SELECT pg_get_viewdef('v3')", " SELECT (ROW(1, 2, NULL)::c3).a AS a;"),
        ],
    );
}

/// Renaming the type prints each stored text again, which must not lose what its `ROW(...)` meant.
#[test]
fn a_stored_row_printed_again_still_follows_its_type() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE c AS (a int, b int); CREATE VIEW v AS SELECT ROW(1,2)::c AS x");
    execute(&mut s, "CREATE FUNCTION f() RETURNS c LANGUAGE sql RETURN ROW(1,2)::c");
    execute(&mut s, "ALTER TYPE c ADD ATTRIBUTE d int; ALTER TYPE c RENAME TO c2; ALTER TYPE c2 ADD ATTRIBUTE e int");
    check(&mut s, &[("SELECT x::text, f()::text FROM v", "(1,2,,)|(1,2,,)")]);
    execute(&mut s, "ALTER TYPE c2 DROP ATTRIBUTE a; ALTER TYPE c2 RENAME TO c3; ALTER TYPE c3 ADD ATTRIBUTE g int");
    check(
        &mut s,
        &[("SELECT x::text, f()::text FROM v", "(2,,,)|(2,,,)"), ("SELECT pg_get_viewdef('v')", " SELECT ROW(2, NULL, NULL, NULL)::c3 AS x;")],
    );
}

/// The same for a default of an argument, a domain or a column.
#[test]
fn a_stored_row_default_follows_the_attributes_of_the_type() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE ct AS (a int, b text)");
    execute(&mut s, "CREATE FUNCTION g(x ct DEFAULT ROW(3,'z')::ct) RETURNS text LANGUAGE sql RETURN x::text");
    execute(&mut s, "CREATE DOMAIN dm AS ct DEFAULT ROW(5,'m')::ct; CREATE TABLE td(i int, c dm, j text DEFAULT (ROW(6,'n')::ct)::text)");
    execute(&mut s, "ALTER TYPE ct ADD ATTRIBUTE z int");
    check(&mut s, &[("SELECT g()", "(3,z,)"), ("INSERT INTO td(i) VALUES (1)", ""), ("SELECT c::text, j FROM td", "(5,m,)|(6,n,)")]);
    execute(&mut s, "ALTER TYPE ct DROP ATTRIBUTE b; ALTER TYPE ct RENAME TO ct2");
    check(&mut s, &[("SELECT g()", "(3,)"), ("INSERT INTO td(i) VALUES (2)", ""), ("SELECT c::text, j FROM td WHERE i = 2", "(5,)|(6,)")]);
}

/// A conflicting row is stored: its `ctid` is read from the row, not taken for that of a new one.
#[test]
fn on_conflict_reads_the_ctid_of_the_conflicting_row() {
    let (_db, mut s) = crate::support::open_main();
    check(
        &mut s,
        &[
            ("CREATE TABLE t(k int PRIMARY KEY, n int)", ""),
            ("INSERT INTO t VALUES (1,0)", ""),
            ("CREATE VIEW v_eq AS SELECT * FROM t WHERE ctid = '(0,1)'", ""),
            ("CREATE VIEW v_hide AS SELECT * FROM t WHERE ctid <> '(0,1)'", ""),
            ("CREATE VIEW v_gt AS SELECT * FROM t WHERE ctid > '(0,0)' AND ctid < '(100,0)'", ""),
            ("CREATE VIEW v_sub AS SELECT * FROM t WHERE EXISTS (SELECT 1 WHERE t.ctid < '(100,0)')", ""),
            ("CREATE VIEW v_chk AS SELECT * FROM t WHERE ctid < '(100,0)' WITH CHECK OPTION", ""),
            ("CREATE VIEW v_chku AS SELECT * FROM t WHERE ctid > '(100,0)' WITH CHECK OPTION", ""),
            ("INSERT INTO v_gt VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=1 RETURNING n", "1"),
            ("INSERT INTO v_sub VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=2 RETURNING n", "2"),
            ("INSERT INTO v_hide VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=3 RETURNING n", "3"),
            ("INSERT INTO v_chk VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=4 RETURNING n", "4"),
            ("INSERT INTO v_chk VALUES (2,1) ON CONFLICT (k) DO UPDATE SET n=5 RETURNING n", "1"),
            ("INSERT INTO v_chku VALUES (3,1) ON CONFLICT (k) DO UPDATE SET n=6 RETURNING n", "44000 new row violates check option for view \"v_chku\""),
            ("INSERT INTO v_chku VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=7 RETURNING n", "55000 conflicting row is not visible through view \"v_chku\""),
            ("TRUNCATE t; INSERT INTO t VALUES (1,0)", ""),
            ("INSERT INTO v_eq VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=8 RETURNING n", "8"),
            ("INSERT INTO v_eq VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=9 RETURNING n", "55000 conflicting row is not visible through view \"v_eq\""),
            ("INSERT INTO v_eq VALUES (4,1) RETURNING n", "1"),
            ("UPDATE v_chk SET n=10 WHERE k=1 RETURNING n", "10"),
            ("CREATE VIEW v_x AS SELECT * FROM t WHERE xmin::text <> '0' AND cmin::text <> '99' AND xmax::text <> '1' AND tableoid='t'::regclass WITH CHECK OPTION", ""),
            ("INSERT INTO v_x VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=11 RETURNING n", "11"),
            ("INSERT INTO v_x VALUES (6,1) RETURNING n", "1"),
            ("CREATE TABLE p(k int PRIMARY KEY, n int) PARTITION BY RANGE(k)", ""),
            ("CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)", ""),
            ("INSERT INTO p VALUES (1,0)", ""),
            ("CREATE VIEW vp AS SELECT * FROM p WHERE ctid < '(100,0)' AND tableoid='p1'::regclass", ""),
            ("CREATE VIEW vpc AS SELECT * FROM p WHERE ctid < '(100,0)' WITH CHECK OPTION", ""),
            ("INSERT INTO vp VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=12 RETURNING n", "12"),
            ("INSERT INTO vpc VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=13 RETURNING n", "13"),
            ("INSERT INTO vpc VALUES (2,1) ON CONFLICT (k) DO UPDATE SET n=14 RETURNING n", "1"),
            ("CREATE ROLE pr220_u", ""),
            ("CREATE TABLE r(k int PRIMARY KEY, n int)", ""),
            ("INSERT INTO r VALUES (1,0)", ""),
            ("ALTER TABLE r ENABLE ROW LEVEL SECURITY", ""),
            ("CREATE POLICY a ON r USING (ctid < '(100,0)' AND tableoid='r'::regclass) WITH CHECK (true)", ""),
            ("GRANT ALL ON r TO pr220_u", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=15 RETURNING n", "42501 new row violates row-level security policy for table \"r\""),
            ("RESET ROLE", ""),
            ("ALTER POLICY a ON r USING (ctid > '(100,0)')", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=16 RETURNING n", "42501 new row violates row-level security policy (USING expression) for table \"r\""),
            ("RESET ROLE", ""),
            ("ALTER POLICY a ON r USING (true) WITH CHECK (ctid > '(100,0)')", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (7,1) ON CONFLICT (k) DO UPDATE SET n=17 RETURNING n", "1"),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=18 RETURNING n", "18"),
            ("RESET ROLE", ""),
        ],
    );
}

/// Release note item 37 (the padding and quoting functions): the worst-case result of
/// `lpad`/`repeat`/`translate` plus its header must be a valid allocation, `4 * len + 4` for a
/// UTF-8 target. The 18.7 server says `54000 requested length too large` for each of these.
#[test]
fn padding_and_repeat_stop_at_the_limit() {
    let (_db, mut s) = crate::support::open_main();
    check(
        &mut s,
        &[
            ("SELECT length(lpad('x', 268435455, 'yz'))", "54000 requested length too large"),
            ("SELECT length(rpad('x', 268435455, 'yz'))", "54000 requested length too large"),
            ("SELECT length(repeat('ab', 536870912))", "54000 requested length too large"),
            ("SELECT length(repeat('ab', 536870910))", "54000 requested length too large"),
            ("SELECT length(translate(repeat('x', 268435455), 'x', 'y'))", "54000 requested length too large"),
        ],
    );
}

/// An argument default written as an uncast `ROW(...)` has a field for each attribute its type has now.
#[test]
fn a_row_argument_default_follows_the_attributes_of_its_type() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE t AS (a int, b int); CREATE TYPE u AS (a int, b int); CREATE DOMAIN du AS u");
    execute(&mut s, "CREATE FUNCTION f(x t DEFAULT row(4,5)) RETURNS text LANGUAGE sql AS 'select x::text'");
    execute(&mut s, "CREATE FUNCTION g(x du DEFAULT row(4,5)) RETURNS text LANGUAGE sql AS 'select x::text'");
    execute(&mut s, "CREATE TABLE tu(k int, x u DEFAULT row(4,5))");
    execute(&mut s, "ALTER TYPE t ADD ATTRIBUTE c int; ALTER TYPE u DROP ATTRIBUTE a, ADD ATTRIBUTE c text");
    check(
        &mut s,
        &[
            ("SELECT f()", "(4,5,)"),
            ("SELECT g()", "(5,)"),
            ("SELECT pg_get_function_arguments('f'::regproc)", "x t DEFAULT ROW(4, 5, NULL)"),
            ("SELECT pg_get_function_arguments('g'::regproc)", "x du DEFAULT ROW(5, NULL)"),
            ("SELECT pg_get_expr(proargdefaults, 0) FROM pg_proc WHERE proname = 'f'", "ROW(4, 5, NULL)"),
            ("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'tu'::regclass", "ROW(5, NULL)"),
        ],
    );
}

/// A range or shell type may be the first temporary object of a session, and the range type is refused to a
/// security-restricted operation like any other temporary type.
#[test]
fn a_range_or_shell_type_creates_the_temporary_schema() {
    let db = Database::in_memory().expect("create");
    for create in [
        "CREATE TYPE pg_temp.r AS RANGE (subtype = int4)",
        "CREATE TYPE pg_temp.sh",
        "CREATE TYPE public.r2 AS RANGE (subtype = int4, multirange_type_name = pg_temp.m2)",
    ] {
        check(&mut session(&db, "main"), &[(create, "")]);
    }
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; CREATE FUNCTION mk() RETURNS int LANGUAGE plpgsql AS 'begin execute ''CREATE TYPE pg_temp.r5 AS RANGE (subtype = int4)''; return 1; end'");
    execute(&mut s, "ALTER FUNCTION mk() OWNER TO u");
    check(
        &mut s,
        &[("CREATE MATERIALIZED VIEW mv AS SELECT mk()", "42501 cannot create a type in a temporary schema within security-restricted operation")],
    );
}

/// DROP OWNED revokes what the current user can revoke (PG runs REVOKE ALL for the role): a role does not
/// take away what others granted to it.
#[test]
fn drop_owned_revokes_as_the_current_user() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE ROLE u; CREATE ROLE v; CREATE TABLE p(k int); CREATE SCHEMA sc");
    execute(&mut s, "GRANT SELECT ON p TO u WITH GRANT OPTION; GRANT USAGE ON SCHEMA sc TO u");
    execute(&mut s, "SET ROLE u; GRANT SELECT ON p TO v; DROP OWNED BY u; RESET ROLE");
    let held = "SELECT has_table_privilege('u', 'p', 'select'), has_table_privilege('v', 'p', 'select'), has_schema_privilege('u', 'sc', 'usage')";
    check(&mut s, &[(held, "t|t|t")]);
    // The superuser acts as the owner, and what rested on the grant option goes too.
    execute(&mut s, "DROP OWNED BY u");
    check(&mut s, &[(held, "f|f|f")]);
}

/// The byte counts in the DETAIL are PostgreSQL's: a delimiter and its value are asked for in one piece
/// with a terminator, and `string_agg` counts the delimiter of its first row.
#[test]
fn joined_strings_report_the_sizes_postgresql_reports() {
    let (_db, mut s) = crate::support::open_main();
    for (sql, len, more) in [
        ("SELECT length(concat_ws(repeat(',', 100000), VARIADIC array_fill('x'::text, array[20000])))", 1073710738, 100002),
        ("SELECT length(array_to_string(array_fill('x'::text, array[20000]), repeat(',', 100000)))", 1073710738, 100002),
        ("SELECT length(string_agg('x', repeat(',', 100000))) FROM generate_series(1, 20000)", 1073710737, 100000),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        let detail = format!("Cannot enlarge string buffer containing {len} bytes by {more} more bytes.");
        assert_eq!(error.detail.as_deref(), Some(detail.as_str()), "{sql}");
    }
}

/// `record[]` does not become an array of a composite type: only an `ARRAY[..]` cast to one is taken apart.
#[test]
fn anonymous_record_arrays_are_not_converted_to_composite_arrays() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE n AS (p int, q int); CREATE TABLE t(x n[])");
    check(
        &mut s,
        &[
            (
                "CREATE FUNCTION a(x n[] DEFAULT array[row(1,2)]) RETURNS text LANGUAGE sql AS 'select 1'",
                "42804 argument of DEFAULT must be type n[], not type record[]",
            ),
            (
                "CREATE TABLE d(x n[] DEFAULT array[row(1,2)])",
                "42804 column \"x\" is of type n[] but default expression is of type record[]",
            ),
            ("INSERT INTO t VALUES (array[row(1,2)])", "42804 column \"x\" is of type n[] but expression is of type record[]"),
            ("SELECT ('{}'::record[])::n[]", "42846 cannot cast type record[] to n[]"),
            ("SELECT ((array[row(1,2)])::n[])::text", "{\"(1,2)\"}"),
        ],
    );
}
