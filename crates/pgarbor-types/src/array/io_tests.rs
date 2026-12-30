use super::*;
use crate::context::IoConfig;

const INT4_ARR: TypeId = TypeId::of(1007);
const TEXT_ARR: TypeId = TypeId::of(1009);

fn with_ctx<R>(f: impl FnOnce(&IoCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    f(&ctx)
}

fn rt(ty: TypeId, s: &str) -> String {
    with_ctx(|ctx| {
        let d = input(ctx, ty, s).unwrap();
        output(ctx, ty, &d).unwrap()
    })
}

fn err(ty: TypeId, s: &str) -> PgError {
    with_ctx(|ctx| input(ctx, ty, s).unwrap_err())
}

fn detail(ty: TypeId, s: &str) -> String {
    err(ty, s).into_inner().detail.unwrap_or_default()
}

#[test]
fn simple_and_bounds() {
    assert_eq!(rt(INT4_ARR, "{1,2}"), "{1,2}");
    assert_eq!(rt(INT4_ARR, " { 1 , 2 } "), "{1,2}");
    assert_eq!(rt(INT4_ARR, "[2:3]={5,6}"), "[2:3]={5,6}");
    assert_eq!(rt(INT4_ARR, "[3]={5,6,7}"), "{5,6,7}");
    assert_eq!(rt(INT4_ARR, "{{1,2},{3,4}}"), "{{1,2},{3,4}}");
    assert_eq!(rt(INT4_ARR, "{}"), "{}");
    assert_eq!(rt(INT4_ARR, "{{}}"), "{}");
    assert_eq!(rt(INT4_ARR, "{1,NULL,null}"), "{1,NULL,NULL}");
}

#[test]
fn text_quoting() {
    assert_eq!(rt(TEXT_ARR, r#"{"a b",NULL,"null",""}"#), r#"{"a b",NULL,"null",""}"#);
    assert_eq!(rt(TEXT_ARR, r#"{"a,b","{x}","\\","\""}"#), r#"{"a,b","{x}","\\","\""}"#);
    assert_eq!(rt(TEXT_ARR, r"{a\ b, c  d }"), r#"{"a b","c  d"}"#);
}

#[test]
fn errors() {
    let e = err(INT4_ARR, "{1,{2}}");
    assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(e.message, "malformed array literal: \"{1,{2}}\"");
    let multi = "Multidimensional arrays must have sub-arrays with matching dimensions.";
    assert_eq!(e.detail.as_deref(), Some(multi));
    assert_eq!(detail(INT4_ARR, "{{1},2}"), multi);
    assert_eq!(detail(INT4_ARR, "{1,2"), "Unexpected end of input.");
    assert_eq!(detail(INT4_ARR, "x"), "Array value must start with \"{\" or dimension information.");
    assert_eq!(detail(INT4_ARR, "{1,,2}"), "Unexpected \",\" character.");
    assert_eq!(detail(INT4_ARR, "{1}x"), "Junk after closing right brace.");
    assert_eq!(detail(INT4_ARR, "[1:2]={1}"), "Specified array dimensions do not match array contents.");
    assert_eq!(detail(INT4_ARR, "[1:2{1,2}"), "Missing \"]\" after array dimensions.");
    assert_eq!(detail(INT4_ARR, "[1:2]{1,2}"), "Missing \"=\" after array dimensions.");
    let e = err(INT4_ARR, "{1,a}");
    assert_eq!(e.message, "invalid input syntax for type integer: \"a\"");
    let e = err(INT4_ARR, "{{{{{{{1}}}}}}}");
    assert_eq!(e.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    assert_eq!(e.message, "number of array dimensions exceeds the maximum allowed (6)");
}

#[test]
fn binary_roundtrip() {
    with_ctx(|ctx| {
        let d = input(ctx, INT4_ARR, "[2:4]={1,NULL,3}").unwrap();
        let b = send(ctx, INT4_ARR, &d).unwrap();
        assert_eq!(&b[..12], &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 23]);
        let d2 = recv(ctx, INT4_ARR, &b).unwrap();
        assert_eq!(d, d2);
        let d = input(ctx, TEXT_ARR, "{{a,b},{NULL,\"\"}}").unwrap();
        let b = send(ctx, TEXT_ARR, &d).unwrap();
        assert_eq!(recv(ctx, TEXT_ARR, &b).unwrap(), d);
        let d = input(ctx, INT4_ARR, "{}").unwrap();
        let b = send(ctx, INT4_ARR, &d).unwrap();
        assert_eq!(recv(ctx, INT4_ARR, &b).unwrap(), d);
    });
}

#[test]
fn array_nulls_off_reads_literal_null() {
    let cfg = IoConfig { array_nulls: false, ..IoConfig::default() };
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let d = input(&ctx, TEXT_ARR, "{NULL,a,null}").unwrap();
    assert_eq!(output(&ctx, TEXT_ARR, &d).unwrap(), r#"{"NULL",a,"null"}"#);
    assert_eq!(rt(TEXT_ARR, "{NULL,a}"), "{NULL,a}");
}

#[test]
fn binary_errors() {
    with_ctx(|ctx| {
        // wrong element type (text instead of int4)
        let mut b = vec![0, 0, 0, 1, 0, 0, 0, 0];
        b.extend_from_slice(&25u32.to_be_bytes());
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        let e = recv(ctx, INT4_ARR, &b).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
        assert!(e.message.starts_with("binary data has array element type 25 ("));
        // too many dimensions
        let e = recv(ctx, INT4_ARR, &[0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 23]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
        // negative ndim
        let e = recv(ctx, INT4_ARR, &[255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 23]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_BINARY_REPRESENTATION);
    });
}
