//! `LANGUAGE C`: refused without a native library, and PostgreSQL's test library (the `regress-library`
//! feature) behaving as `regress.c` does. Expectations from PostgreSQL 18.7's regression files.
use crate::support::{execute, session};
use pgarbor::Database;

#[cfg(not(feature = "regress-library"))]
#[test]
fn c_functions_are_refused_without_a_library() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE C AS 'nosuchfile'",
        "CREATE FUNCTION f(oid, oid) RETURNS bool LANGUAGE C AS '/nowhere/regress.so', 'binary_coercible'",
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "C language functions is not supported by PGArbor yet"));
    }
}

#[cfg(feature = "regress-library")]
mod with_the_test_library {
    use super::*;
    use crate::support::rows;
    use pgarbor_types::Datum;

    #[test]
    fn path_and_locale_library_functions_run() {
        let db = Database::in_memory().expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE FUNCTION test_relpath() RETURNS void AS 'regress' LANGUAGE C");
        execute(&mut s, "CREATE FUNCTION test_pg_locale_apis(oid) RETURNS void AS 'regress' LANGUAGE C STRICT");
        execute(&mut s, "SELECT test_relpath()");
        for name in ["\"C\"", "ucs_basic", "pg_c_utf8", "en-x-icu"] {
            execute(&mut s, &format!("SELECT test_pg_locale_apis(to_regcollation('{name}'))"));
        }
    }

    #[test]
    fn a_support_function_gives_rows_and_selectivity() {
        let db = Database::in_memory().expect("create");
        let mut s = session(&db, "main");
        for sql in [
            "CREATE TABLE t (a int, b int)",
            "INSERT INTO t SELECT g, g FROM generate_series(1, 10000) g",
            "ANALYZE t",
            "CREATE FUNCTION test_support_func(internal) RETURNS internal AS 'regress', 'test_support_func' LANGUAGE C STRICT",
            "CREATE FUNCTION my_eq(int, int) RETURNS bool LANGUAGE internal AS 'int4eq'",
            "CREATE FUNCTION my_series(int, int) RETURNS SETOF int LANGUAGE internal AS 'generate_series_int4' SUPPORT test_support_func",
        ] {
            execute(&mut s, sql);
        }
        let plan = |s: &mut _, q: &str| format!("{:?}", rows(s, &format!("EXPLAIN {q}")));
        let filter = "SELECT * FROM t WHERE my_eq(a, 42)";
        assert!(!plan(&mut s, filter).contains("rows=1 "));
        execute(&mut s, "ALTER FUNCTION my_eq(int, int) SUPPORT test_support_func");
        assert!(plan(&mut s, filter).contains("rows=1 "), "{}", plan(&mut s, filter));
        assert!(plan(&mut s, "SELECT * FROM my_series(1, 10)").contains("rows=10 "));
    }

    #[test]
    fn functions_are_made_found_and_called() {
        let db = Database::in_memory().expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "LOAD 'regress'");
        for (sql, state, message) in [
            (
                "CREATE FUNCTION f(int) RETURNS int LANGUAGE C AS 'nosuchfile'",
                "58P01",
                "could not access file \"nosuchfile\": No such file or directory",
            ),
            (
                "CREATE FUNCTION f(int) RETURNS int LANGUAGE C AS 'regress', 'nosuchsymbol'",
                "42883",
                "could not find function \"nosuchsymbol\" in file \"regress\"",
            ),
        ] {
            let e = s.simple_query(sql).expect_err(sql);
            assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
        }
        execute(&mut s, "CREATE FUNCTION binary_coercible(oid, oid) RETURNS bool AS '$libdir/regress' LANGUAGE C STRICT");
        let got = rows(&mut s, "SELECT binary_coercible(25, 1043), binary_coercible(23, 20), binary_coercible(NULL, 20)");
        assert_eq!(got, vec![vec![Datum::Bool(true), Datum::Bool(false), Datum::Null]]);
        let got = rows(&mut s, "SELECT prosrc, probin FROM pg_proc WHERE proname = 'binary_coercible'");
        assert_eq!(got, vec![vec![Datum::Text("binary_coercible".into()), Datum::Text("$libdir/regress".into())]]);
        execute(&mut s, "CREATE ROLE plain");
        execute(&mut s, "GRANT CREATE ON SCHEMA public TO plain");
        execute(&mut s, "SET ROLE plain");
        let e = s.simple_query("CREATE FUNCTION g() RETURNS bool AS 'regress', 'test_atomic_ops' LANGUAGE C").expect_err("role");
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "permission denied for language c"));
    }

    #[test]
    fn a_trigger_function_keeps_the_old_row() {
        let db = Database::in_memory().expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE FUNCTION trigger_return_old() RETURNS trigger AS 'regress' LANGUAGE C");
        execute(&mut s, "CREATE TABLE t (a int, gone int, b text)");
        execute(&mut s, "ALTER TABLE t DROP gone");
        execute(&mut s, "CREATE TRIGGER keep BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION trigger_return_old()");
        execute(&mut s, "INSERT INTO t VALUES (1, 'x')");
        execute(&mut s, "UPDATE t SET a = 2, b = 'y'");
        assert_eq!(rows(&mut s, "SELECT * FROM t"), vec![vec![Datum::Int4(1), Datum::Text("x".into())]]);
    }

    #[test]
    fn conversions_report_how_far_they_came_and_pglz_round_trips() {
        let db = Database::in_memory().expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE FUNCTION test_enc_conversion(bytea, name, name, bool, validlen OUT int, result OUT bytea) AS 'regress', 'test_enc_conversion' LANGUAGE C STRICT");
        let got = rows(&mut s, "SELECT * FROM test_enc_conversion('\\x61c3a9c3', 'UTF8', 'LATIN1', true)");
        assert_eq!(got, vec![vec![Datum::Int4(3), Datum::Bytea(vec![0x61, 0xe9])]]);
        execute(&mut s, "CREATE FUNCTION c(bytea) RETURNS bytea AS 'regress', 'test_pglz_compress' LANGUAGE C STRICT");
        execute(&mut s, "CREATE FUNCTION d(bytea, int4, bool) RETURNS bytea AS 'regress', 'test_pglz_decompress' LANGUAGE C STRICT");
        let got = rows(&mut s, "SELECT d(c(convert_to(repeat('abcd', 100), 'UTF8')), 400, true) = convert_to(repeat('abcd', 100), 'UTF8')");
        assert_eq!(got, vec![vec![Datum::Bool(true)]]);
        let e = s.simple_query("SELECT d('\\x010100', 1024, false)").map(|_| ()).err();
        assert_eq!(e.map(|e| e.message), Some("pglz_decompress failed".into()));
    }
}

#[cfg(feature = "regress-library")]
#[test]
fn a_type_over_native_input_and_output_takes_modifiers_and_refuses_bad_text_outright() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION widget_in(cstring) RETURNS widget AS 'regress' LANGUAGE C STRICT IMMUTABLE");
    execute(&mut s, "CREATE FUNCTION widget_out(widget) RETURNS cstring AS 'regress' LANGUAGE C STRICT IMMUTABLE");
    execute(
        &mut s,
        "CREATE TYPE widget (internallength = 24, input = widget_in, output = widget_out, \
         typmod_in = numerictypmodin, typmod_out = numerictypmodout, alignment = double)",
    );
    execute(&mut s, "CREATE TABLE t (w widget(42,13))");
    execute(&mut s, "INSERT INTO t VALUES ('(-44,5.5,12)')");
    let got = crate::support::rows(&mut s, "SELECT w::text, format_type(atttypid, atttypmod) FROM t, pg_attribute WHERE attrelid = 't'::regclass AND attname = 'w'");
    let text = |v: &str| pgarbor_types::Datum::Text(v.into());
    assert_eq!(got, vec![vec![text("(-44,5.5,12)"), text("widget(42,13)")]]);
    let sql = "SELECT pg_input_is_valid('{\"(1,2)\"}', 'widget[]')";
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!(e.message, "invalid input syntax for type widget: \"(1,2)\"");
}

/// PG hands the modifier to the input function where a column or a row says it (COPY, record input), not for
/// literals and casts. Every outcome is PostgreSQL 18.7's.
#[test]
fn a_type_over_a_builtin_input_takes_its_modifier_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create type mv",
        "create function mvin(cstring, oid, integer) returns mv language internal strict immutable as 'varcharin'",
        "create function mvout(mv) returns cstring language internal strict immutable as 'varcharout'",
        "create type mv (input = mvin, output = mvout)",
        "alter type mv set (typmod_in = varchartypmodin, typmod_out = varchartypmodout)",
        "create table w(v mv(3))",
        "insert into w select 'abcdefg'",
        "create domain mvd as mv",
    ] {
        execute(&mut s, sql);
    }
    for (sql, expected) in [
        ("select 'abcdef'::mv(3)", "abcdef"),
        ("select v, format_type(atttypid, atttypmod) from w, pg_attribute where attrelid = 'w'::regclass and attname = 'v'", "abcdefg|mv(3)"),
        ("select '(abcdef)'::w", "22001 value too long for type character varying(3)"),
        (
            "select typinput::text, typoutput::text, typreceive::text, typmodin::text from pg_type where typname = 'mvd'",
            "domain_in|mvout|domain_recv|-",
        ),
        ("alter type mv set (typmod_in = varcharin)", "42883 function varcharin(cstring[]) does not exist"),
        (
            "alter type mv set (subscript = array_subscript_handler)",
            "42P17 user-defined types cannot use subscripting function array_subscript_handler",
        ),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), expected, "{sql}");
    }
    execute(&mut s, "create type sh");
    assert_eq!(
        crate::support::seen(&mut s, "create table v(x sh(3))"),
        "42601 type modifier cannot be specified for shell type \"sh\""
    );
}

/// ELEMENT on a fixed-size type, and a definition whose layout is not that of its input function: both can
/// be declared, as in PostgreSQL. What PGArbor cannot do with them is refused.
#[cfg(feature = "regress-library")]
#[test]
fn element_types_and_mismatched_layouts_are_declared() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create type cb",
        "create function int44in(cstring) returns cb as 'regress' language c strict immutable",
        "create function int44out(cb) returns cstring as 'regress' language c strict immutable",
        "create type cb (internallength = 16, input = int44in, output = int44out, element = int4)",
        "create table c(b cb)",
        "insert into c values ('1,2,3,4')",
        "create type bt",
        "create function bt_in(cstring) returns bt as 'boolin' language internal immutable strict",
        "create function bt_out(bt) returns cstring as 'boolout' language internal immutable strict",
        "create type bt (input = bt_in, output = bt_out)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        crate::support::seen(&mut s, "select typelem::regtype::text, typsubscript::text from pg_type where typname = 'cb'"),
        "integer|raw_array_subscript_handler"
    );
    for sql in ["select b[0] from c", "update c set b[0] = 1", "select 't'::bt"] {
        assert!(crate::support::seen(&mut s, sql).starts_with("0A000 "), "{sql}");
    }
}

/// The checks PostgreSQL makes on a new replication origin's name come first.
#[test]
fn a_replication_origin_name_is_checked() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (name, code, message) in [
        ("repeat('a', 513)", "54000", "replication origin name is too long"),
        ("'pg_x'", "42939", "replication origin name \"pg_x\" is reserved"),
        ("'regress_o'", "0A000", "function pg_replication_origin_create is not supported by PGArbor yet"),
    ] {
        let e = s.simple_query(&format!("SELECT pg_replication_origin_create({name})")).expect_err(name);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message));
    }
}
