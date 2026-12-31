use super::*;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::registry::builtin_env;

fn with_ctx<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &io,
        session: &session,
        arg_types: &[],
        result_type: TypeId::BOOL,
        collation: 0,
    };
    f(&ctx)
}

fn code_of(e: &PgError) -> &str {
    e.sqlstate.code()
}

#[test]
fn like_basic() {
    assert!(like("abc", "a%").unwrap());
    assert!(like("abc", "abc").unwrap());
    assert!(!like("abc", "ab").unwrap());
    assert!(like("", "%").unwrap());
    assert!(!like("", "_").unwrap());
    assert!(like("abc", "%%_c").unwrap());
    assert!(!like("abc", "a_").unwrap());
    assert!(like("abcabc", "%bc").unwrap());
    assert!(like("abcabd", "%abc%").unwrap());
    assert!(like("héllo", "h_llo").unwrap());
}

#[test]
fn like_escapes() {
    assert!(like("a_c", "a\\_c").unwrap());
    assert!(!like("abc", "a\\_c").unwrap());
    assert!(!like("x", "a\\").unwrap());
    assert!(!like("", "a\\").unwrap());
    let e = like("ab\\", "ab\\").unwrap_err();
    assert_eq!(code_of(&e), "22025");
    assert_eq!(e.message, "LIKE pattern must not end with escape character");
    let e = like("xyz", "%\\").unwrap_err();
    assert_eq!(code_of(&e), "22025");
}

#[test]
fn ilike_case() {
    assert!(ilike("ABC", "a%").unwrap());
    assert!(ilike("abc", "A_C").unwrap());
    assert!(ilike("İ", "i").unwrap());
    assert!(!ilike("İ", "i_").unwrap());
    assert!(!ilike("ABC", "a\\_c").unwrap());
}

#[test]
fn bytea_like() {
    assert!(like_bytes(b"abc", b"a%").unwrap());
    assert!(like_bytes(b"a\xffc", b"a_c").unwrap());
    assert_eq!(like_bytes(b"ab\\", b"ab\\").unwrap_err().sqlstate.code(), "22025");
}

#[test]
fn bytea_escape_uses_bytes_including_nul() {
    let pattern = like_escape_units(b"a\0_", b"\0").unwrap();
    assert!(like_bytes(b"a_", &pattern).unwrap());
    assert!(!like_bytes(b"ax", &pattern).unwrap());
    assert_eq!(like_escape_units(b"_", "é".as_bytes()).unwrap_err().sqlstate.code(), "22025");
    assert!(like_bytes(b"\0", b"_").unwrap());
}

#[test]
fn like_escape_rewrite() {
    let e = like_escape_text("x", "ab").unwrap_err();
    assert_eq!(code_of(&e), "22025");
    assert_eq!(e.message, "invalid escape string");
    assert_eq!(e.hint.as_deref(), Some("Escape string must be empty or one character."));
    assert_eq!(like_escape_text("a#_b", "#").unwrap(), "a\\_b");
    assert_eq!(like_escape_text("a\\b", "").unwrap(), "a\\\\b");
    assert_eq!(like_escape_text("a\\b", "\\").unwrap(), "a\\b");
    assert_eq!(like_escape_text("##x", "#").unwrap(), "\\#x");
}

#[test]
fn similar_conversion() {
    assert_eq!(similar_to_escape_text("a%b_", None).unwrap(), "^(?:a.*b.)$");
    assert_eq!(similar_to_escape_text("a#\"b#\"c", Some("#")).unwrap(), "^(?:a){1,1}?(b){1,1}(?:c)$");
    assert_eq!(similar_to_escape_text("[^a].$", None).unwrap(), "^(?:[^a]\\.\\$)$");
    assert_eq!(similar_to_escape_text("(a|b)", None).unwrap(), "^(?:(?:a|b))$");
    assert_eq!(similar_to_escape_text("a", Some("")).unwrap(), "^(?:a)$");
    let e = similar_to_escape_text("a#\"b#\"c#\"", Some("#")).unwrap_err();
    assert_eq!(code_of(&e), "2200C");
    let e = similar_to_escape_text("a", Some("ab")).unwrap_err();
    assert_eq!(code_of(&e), "22025");
}

#[test]
fn prefix_extraction() {
    assert_eq!(like_fixed_prefix("abc%").unwrap(), ("abc".to_string(), false));
    assert_eq!(like_fixed_prefix("ab\\%c").unwrap(), ("ab%c".to_string(), true));
    assert_eq!(like_fixed_prefix("%x").unwrap(), (String::new(), false));
    assert_eq!(like_fixed_prefix("abc").unwrap(), ("abc".to_string(), true));
    assert_eq!(like_fixed_prefix("ab_").unwrap(), ("ab".to_string(), false));
}

#[test]
fn registry_wrappers() {
    with_ctx(|ctx| {
        let args = [Datum::text("abc"), Datum::text("a%")];
        assert_eq!(like_fn(&args, ctx).unwrap(), Datum::Bool(true));
        assert_eq!(not_like_fn(&args, ctx).unwrap(), Datum::Bool(false));
        let args = [Datum::Null, Datum::text("a%")];
        assert_eq!(similar_escape_fn(&args, ctx).unwrap(), Datum::Null);
        let args = [Datum::text("a%b_"), Datum::Null];
        assert_eq!(similar_escape_fn(&args, ctx).unwrap(), Datum::text("^(?:a.*b.)$"));
        let args = [Datum::text("x"), Datum::text("ab")];
        assert!(like_escape_fn(&args, ctx).is_err());
    });
    assert!(lookup_is_some("textlike"));
    assert!(lookup_is_some("similar_to_escape_1"));
    assert!(!lookup_is_some("int4pl"));
}

fn lookup_is_some(src: &'static str) -> bool {
    let proc = BuiltinProc {
        oid: 0,
        name: "t",
        namespace: 11,
        kind: crate::catalog_data::ProcKind::Function,
        ret: 16,
        retset: false,
        volatility: crate::catalog_data::Volatility::Immutable,
        strict: true,
        nargs: 2,
        ndefaults: 0,
        arg_types: &[25, 25],
        variadic: 0,
        prosrc: src,
        lang: 12,
        all_arg_types: &[],
        arg_modes: &[],
        arg_names: &[],
        arg_defaults: "",
        module: crate::catalog_data::ImplModule::Like,
    };
    lookup(&proc).is_some()
}
