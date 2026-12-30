use super::*;
use crate::context::{IoConfig, TestSession};
use crate::registry;
use pgarbor_common::Oid;

fn run(oid: Oid, args: &[Datum], types: &[TypeId]) -> Result<Datum> {
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: types,
        result_type: TypeId::TEXT,
        collation: 0,
    };
    crate::func::implementation(oid)?.call(args, &ctx)
}

fn text(d: Result<Datum>) -> String {
    match d {
        Ok(Datum::Text(s)) => s,
        Ok(_) => panic!("expected text result"),
        Err(e) => panic!("unexpected error: {}", e.message),
    }
}

fn err(d: Result<Datum>) -> (String, String) {
    let e = d.expect_err("expected an error").into_inner();
    (e.sqlstate.code().to_string(), e.message)
}

fn t(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

#[test]
fn quote_ident_rules() {
    assert_eq!(quote_identifier("abc").unwrap(), "abc");
    assert_eq!(quote_identifier("_x1").unwrap(), "_x1");
    assert_eq!(quote_identifier("select").unwrap(), "\"select\"");
    assert_eq!(quote_identifier("Abc").unwrap(), "\"Abc\"");
    assert_eq!(quote_identifier("").unwrap(), "\"\"");
    assert_eq!(quote_identifier("a\"b").unwrap(), "\"a\"\"b\"");
    assert_eq!(quote_identifier("a$b").unwrap(), "\"a$b\"");
    assert_eq!(quote_identifier("1abc").unwrap(), "\"1abc\"");
    assert_eq!(quote_identifier_with("abc", true).unwrap(), "\"abc\"");
    assert_eq!(quote_identifier_with("_x1", true).unwrap(), "\"_x1\"");
    assert_eq!(quote_identifier_with("", true).unwrap(), "\"\"");
    assert_eq!(quote_identifier_with("a\"b", true).unwrap(), "\"a\"\"b\"");
}

#[test]
fn quote_all_identifiers_in_quote_ident_and_format() {
    let cfg = IoConfig { quote_all_identifiers: true, ..IoConfig::default() };
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[TypeId::TEXT, TypeId::TEXT],
        result_type: TypeId::TEXT,
        collation: 0,
    };
    let qi = crate::func::implementation(1282).unwrap().call(&[t("abc")], &ctx);
    assert_eq!(text(qi), "\"abc\"");
    let fmt = crate::func::implementation(3539).unwrap().call(&[t("SELECT %I"), t("abc")], &ctx);
    assert_eq!(text(fmt), "SELECT \"abc\"");
}

#[test]
fn quote_literal_rules() {
    assert_eq!(quote_literal("ab").unwrap(), "'ab'");
    assert_eq!(quote_literal("a'b").unwrap(), "'a''b'");
    assert_eq!(quote_literal("a'b\\c").unwrap(), "E'a''b\\\\c'");
}

#[test]
fn format_positional_and_sequential() {
    let r = run(3539, &[t("%2$s %1$s %s"), t("a"), t("b")], &[TypeId::TEXT; 3]);
    assert_eq!(text(r), "b a b");
}

#[test]
fn format_errors() {
    let (code, msg) = err(run(3539, &[t("%z"), Datum::Int4(1)], &[TypeId::TEXT, TypeId::INT4]));
    assert_eq!(code, "22023");
    assert_eq!(msg, "unrecognized format() type specifier \"z\"");
    let (code, msg) = err(run(3539, &[t("%s %s"), t("a")], &[TypeId::TEXT; 2]));
    assert_eq!(code, "22023");
    assert_eq!(msg, "too few arguments for format()");
    let (code, _) = err(run(3539, &[t("%")], &[TypeId::TEXT]));
    assert_eq!(code, "22023");
    let (code, msg) = err(run(3539, &[t("%I"), Datum::Null], &[TypeId::TEXT, TypeId::UNKNOWN]));
    assert_eq!(code, "22004");
    assert_eq!(msg, "null values cannot be formatted as an SQL identifier");
}

#[test]
fn format_width_flags_and_percent() {
    assert_eq!(text(run(3539, &[t("%-5s|"), t("ab")], &[TypeId::TEXT; 2])), "ab   |");
    assert_eq!(text(run(3539, &[t("%5s|"), t("ab")], &[TypeId::TEXT; 2])), "   ab|");
    assert_eq!(
        text(run(3539, &[t("%*s|"), Datum::Int4(5), t("ab")], &[TypeId::TEXT, TypeId::INT4, TypeId::TEXT])),
        "   ab|"
    );
    assert_eq!(text(run(3539, &[t("%%")], &[TypeId::TEXT])), "%");
    assert_eq!(text(run(3540, &[t("100%%")], &[TypeId::TEXT])), "100%");
}

#[test]
fn format_null_handling() {
    assert_eq!(text(run(3539, &[t("[%s][%L]"), Datum::Null, Datum::Null], &[TypeId::TEXT, TypeId::UNKNOWN, TypeId::UNKNOWN])), "[][NULL]");
    assert!(matches!(run(3539, &[Datum::Null, t("x")], &[TypeId::TEXT, TypeId::TEXT]), Ok(Datum::Null)));
}

#[test]
fn concat_skips_nulls() {
    let r = run(3058, &[t("a"), Datum::Null, Datum::Int4(1)], &[TypeId::TEXT, TypeId::UNKNOWN, TypeId::INT4]);
    assert_eq!(text(r), "a1");
    assert_eq!(text(run(3058, &[], &[])), "");
}

#[test]
fn concat_ws_skips_nulls() {
    let types = [TypeId::TEXT, TypeId::TEXT, TypeId::UNKNOWN, TypeId::TEXT];
    let r = run(3059, &[t(","), t("a"), Datum::Null, t("b")], &types);
    assert_eq!(text(r), "a,b");
    assert!(matches!(run(3059, &[Datum::Null, t("a")], &[TypeId::TEXT, TypeId::TEXT]), Ok(Datum::Null)));
}

#[test]
fn radix_conversions() {
    assert_eq!(text(run(2089, &[Datum::Int4(-1)], &[TypeId::INT4])), "ffffffff");
    assert_eq!(text(run(2090, &[Datum::Int8(-1)], &[TypeId::INT8])), "ffffffffffffffff");
    assert_eq!(text(run(2089, &[Datum::Int4(0)], &[TypeId::INT4])), "0");
    assert_eq!(text(run(6332, &[Datum::Int4(8)], &[TypeId::INT4])), "10");
    assert_eq!(text(run(6330, &[Datum::Int4(5)], &[TypeId::INT4])), "101");
}

#[test]
fn quote_nullable_null_is_unquoted() {
    assert_eq!(text(run(1289, &[Datum::Null], &[TypeId::UNKNOWN])), "NULL");
    assert_eq!(text(run(1289, &[t("a")], &[TypeId::TEXT])), "'a'");
    assert_eq!(text(run(1282, &[t("select")], &[TypeId::TEXT])), "\"select\"");
}

#[test]
fn lookup_covers_owned_procs() {
    for oid in [1282u32, 1283, 1285, 1289, 1290, 2089, 2090, 3058, 3059, 3539, 3540, 6330, 6331, 6332, 6333] {
        let p = crate::catalog_data::builtin_proc(oid).expect("proc row");
        assert!(lookup(p).is_some(), "proc {oid} should be implemented");
    }
}
