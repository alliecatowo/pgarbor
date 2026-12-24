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

/// A builtin input function reads the modifier, which a user type does not hand on yet.
#[test]
fn a_type_over_a_builtin_input_takes_no_modifier_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE money2");
    execute(&mut s, "CREATE FUNCTION money2_in(cstring) RETURNS money2 LANGUAGE internal STRICT IMMUTABLE AS 'numeric_in'");
    execute(&mut s, "CREATE FUNCTION money2_out(money2) RETURNS cstring LANGUAGE internal STRICT IMMUTABLE AS 'numeric_out'");
    let sql = "CREATE TYPE money2 (input = money2_in, output = money2_out, \
               typmod_in = numerictypmodin, typmod_out = numerictypmodout)";
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", "CREATE TYPE option typmod_in is not supported by PGArbor yet"));
}
