use super::*;
use super::regex_funcs::replace_core;
use super::regex_vm::{Vm, STEP_LIMIT, UNSET};
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::text::encoding::encode_raw_bytes;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;

fn re(p: &str) -> Regex {
    compile(p, RegexFlags::default()).unwrap()
}
fn rei(p: &str) -> Regex {
    compile(p, parse_flags("i").unwrap()).unwrap()
}
fn m(p: &str, s: &str) -> bool {
    is_match(&re(p), s).unwrap()
}
fn whole(p: &str, s: &str) -> Option<String> {
    find_at(&re(p), s, 0).unwrap().map(|x| s[x.whole.0..x.whole.1].to_string())
}
fn t(s: &str) -> Datum {
    Datum::Text(s.to_string())
}
fn call<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let env = crate::registry::builtin_env();
    let io = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx { env, io: &io, session: &sess, arg_types: &[], result_type: TypeId::TEXT, collation: 0 };
    f(&ctx)
}
fn arr(d: &Datum) -> Vec<Option<String>> {
    d.as_array()
        .unwrap()
        .items
        .iter()
        .map(|x| match x {
            Datum::Text(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}
fn s(x: &str) -> Option<String> {
    Some(x.to_string())
}

#[test]
fn fixed_count_keeps_nested_preferences() {
    let groups = |p: &str, text: &str| {
        let m = find_at(&re(p), text, 0).unwrap().unwrap();
        m.groups.iter().map(|g| g.map_or("NULL", |g| &text[g.0..g.1]).to_string()).collect::<Vec<_>>()
    };
    // PostgreSQL 18.6 answers.
    assert_eq!(groups("^((a+?)(a+)){1,1}$", "aaa"), ["aaa", "a", "aa"]);
    assert_eq!(groups("^((a+?)(a+)){1,1}?$", "aaa"), ["aaa", "a", "aa"]);
    assert_eq!(groups("^((a+)(a+)){1,1}?$", "aaa"), ["aaa", "aa", "a"]);
    assert_eq!(groups("((a+?)(a+?)){1,1}", "aaab"), ["aaa", "a", "aa"]);
    assert_eq!(groups("((a+)(b+?)){1,1}?", "aaabbb"), ["aaab", "aaa", "b"]);
    assert_eq!(groups("^((a+?)(a+)){1,1}(a*)$", "aaaa"), ["aaaa", "a", "aaa", ""]);
    assert_eq!(groups("^((a+)(a+?)){1,1}?(a*)$", "aaaa"), ["aa", "a", "a", "aa"]);
    assert_eq!(groups("^((a+?)(a+)){2,2}$", "aaaaa"), ["aa", "a", "a"]);
}

#[test]
fn compile_errors() {
    let e = compile("(", RegexFlags::default()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "2201B");
    assert_eq!(e.message, "invalid regular expression: parentheses () not balanced");
    let msg = |p: &str| compile(p, RegexFlags::default()).unwrap_err().into_inner().message;
    assert_eq!(msg("["), "invalid regular expression: brackets [] not balanced");
    assert_eq!(msg("a{2,1}"), "invalid regular expression: invalid repetition count(s)");
    assert_eq!(msg("a{300}"), "invalid regular expression: invalid repetition count(s)");
    assert_eq!(msg("*a"), "invalid regular expression: quantifier operand invalid");
    assert_eq!(msg("a**"), "invalid regular expression: quantifier operand invalid");
    assert_eq!(msg("\\"), "invalid regular expression: invalid escape \\ sequence");
    assert_eq!(msg("\\q"), "invalid regular expression: invalid escape \\ sequence");
    assert_eq!(msg("(a)\\2"), "invalid regular expression: invalid backreference number");
    assert_eq!(msg("[z-a]"), "invalid regular expression: invalid character range");
    assert_eq!(msg("[[:foo:]]"), "invalid regular expression: invalid character class");
    assert_eq!(msg("a)"), "invalid regular expression: parentheses () not balanced");
    assert_eq!(msg("a{1"), "invalid regular expression: braces {} not balanced");
}

#[test]
fn flags() {
    let e = parse_flags("z").unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
    assert_eq!(e.message, "invalid regular expression option: \"z\"");
    let f = parse_flags("gi").unwrap();
    assert!(f.global && f.case_insensitive && !f.newline_sensitive);
    let f = parse_flags("n").unwrap();
    assert!(f.newline_sensitive);
    let f = parse_flags("p").unwrap();
    assert!(f.partial_newline && !f.newline_sensitive);
    let f = parse_flags("w").unwrap();
    assert!(f.inverse_partial_newline);
    assert!(parse_flags("q").unwrap().literal);
    assert!(parse_flags("b").unwrap().basic);
}

#[test]
fn basic_matching() {
    assert!(m("abc", "xxabcxx"));
    assert!(!m("abd", "xxabcxx"));
    assert!(m("^abc$", "abc"));
    assert!(!m("^abc$", "abcd"));
    assert!(m("a.c", "abc"));
    assert!(m("a|b", "b"));
    assert!(m("[[:digit:]]+", "ab12"));
    assert!(!m("[[:digit:]]+", "abcd"));
    assert!(m("\\d{3}", "a123"));
    assert!(!m("\\d{3}", "a12"));
    assert!(m("\\yfoo\\y", "a foo b"));
    assert!(!m("\\yfoo\\y", "afoob"));
    assert!(m("\\mfoo\\M", "a foo"));
    assert!(m("[]a]", "]"));
    assert!(m("[^]a]", "b"));
    assert!(m("[a-]", "-"));
    assert!(m("a{0}b", "b"));
    assert!(m("x*", ""));
    assert!(is_match(&rei("B"), "abc").unwrap());
    assert!(!is_match(&re("B"), "abc").unwrap());
    assert!(m("\\.", "a.b"));
    assert!(!m("\\.", "ab"));
}

#[test]
fn lookaround_and_backrefs() {
    assert!(m("^(?=x)", "xy"));
    assert!(!m("^(?=y)", "xy"));
    assert!(m("^(?!y)", "xy"));
    assert!(m("(?<=a)b", "ab"));
    assert!(!m("(?<=a)b", "cb"));
    assert!(m("(?<!a)b", "cb"));
    assert!(m("(\\w)\\1", "aa"));
    assert!(!m("(\\w)\\1", "ab"));
    assert!(m("(a)\\1", "aa"));
    assert!(is_match(&rei("(a)\\1"), "aA").unwrap());
}

#[test]
fn backref_search_loop_tries_end_start_like_postgres() {
    // PostgreSQL's search pass reads `\1` as any text, finds its first match at 0, and then
    // never tries the end of the subject, so the match at the end is not reported.
    assert!(!m("$()|^\\1", "a"));
    assert!(m("$()|^\\1", ""));
    assert!(m("$()|^\\1", "ab"));
    assert!(m("()\\1|$", "a"));
    assert!(m("$()|b\\1", "ab"));
}

#[test]
fn backref_search_copy_reaches_the_end() {
    // PostgreSQL's search pass copies group 1 for `\1` (not "any text"), so `(a)\1` finds the
    // end of the subject through `$`. Oracle: 'ab' ~ '(a)\1|$' is true, and so are the rest.
    assert!(m("(a)\\1|$", "ab"));
    assert!(m("(a)\\1|$", "a"));
    assert!(m("(a)\\1|$", "abab"));
    assert!(m("x*$|(a)\\1", "abab"));
    assert!(m("(a)(b)\\2|$", "ab"));
    assert!(!m("(a)(b)\\2|x", "ab"));
    // Oracle (PostgreSQL 18.6): groups dropped by {0} and back references to them.
    assert!(!m("(.){0}(\\1)", "xxx"));
    assert!(!m("((.)){0}(\\2)", "xxx"));
    assert!(m("((.)){0}(\\2){0}", "xyz"));
    assert!(!m("^(.)\\1|\\1.", "abcdef"));
    assert!(!m("^((.)\\2|..)\\2", "abadef"));
}

#[test]
fn longest_semantics() {
    assert_eq!(whole("a|ab", "ab").as_deref(), Some("ab"));
    assert_eq!(whole("a*", "aaa").as_deref(), Some("aaa"));
    assert_eq!(whole("a*?", "aaa").as_deref(), Some(""));
    assert_eq!(whole("a+?", "aaa").as_deref(), Some("a"));
    assert_eq!(whole("a*(ab)?", "aab").as_deref(), Some("aab"));
    assert_eq!(whole("o.b", "foobar").as_deref(), Some("oob"));
    assert_eq!(whole("(a|ab)(c|bcd)", "abcd").as_deref(), Some("abcd"));
}

#[test]
fn captures() {
    let r = re("(bar)(beque)");
    let mt = find_at(&r, "foobarbequebaz", 0).unwrap().unwrap();
    assert_eq!(mt.whole, (3, 11));
    assert_eq!(mt.groups, vec![Some((3, 6)), Some((6, 11))]);
    let r = re("(a)|(b)");
    let mt = find_at(&r, "b", 0).unwrap().unwrap();
    assert_eq!(mt.groups, vec![None, Some((0, 1))]);
}

#[test]
fn find_at_offset() {
    let r = re("a");
    let mt = find_at(&r, "aXa", 1).unwrap().unwrap();
    assert_eq!(mt.whole, (2, 3));
    // ^ does not match at the search offset
    assert!(find_at(&re("^a"), "aXa", 2).unwrap().is_none());
    assert_eq!(find_at(&re("é"), "aé", 1).unwrap().unwrap().whole, (1, 3));
}

#[test]
fn newline_modes() {
    let n = parse_flags("n").unwrap();
    assert!(is_match(&compile("^b", n).unwrap(), "a\nb").unwrap());
    assert!(!is_match(&compile("a.b", n).unwrap(), "a\nb").unwrap());
    assert!(is_match(&compile("a.b", RegexFlags::default()).unwrap(), "a\nb").unwrap());
    assert!(!is_match(&compile("a[^x]b", n).unwrap(), "a\nb").unwrap());
    assert!(!is_match(&re("^b"), "a\nb").unwrap());
}

#[test]
fn expanded_literal_and_embedded() {
    let x = parse_flags("x").unwrap();
    assert!(is_match(&compile("a b # comment\n c", x).unwrap(), "abc").unwrap());
    let q = parse_flags("q").unwrap();
    assert!(is_match(&compile("a.c*", q).unwrap(), "xa.c*").unwrap());
    assert!(!is_match(&compile("a.c*", q).unwrap(), "abc").unwrap());
    assert!(m("***=a.c", "a.c"));
    assert!(!m("***=a.c", "abc"));
    assert!(m("(?i)ABC", "abc"));
    assert!(m("(?x) a b ", "ab"));
    assert!(m("(?:a)(?#comment)b", "ab"));
    let b = parse_flags("b").unwrap();
    assert!(is_match(&compile("a\\(b\\)\\1", b).unwrap(), "abb").unwrap());
    assert!(is_match(&compile("a+b", b).unwrap(), "a+b").unwrap());
    assert!(is_match(&compile("a\\{2\\}", b).unwrap(), "aa").unwrap());
}

#[test]
fn similar_form() {
    // Output shape of similar_to_escape for substring(... similar ...)
    assert_eq!(whole("^(?:a){1,1}?(b+)(?:c)$", "abbc").as_deref(), Some("abbc"));
    let r = re("^(?:%){1,1}?(o.b){1,1}(?:.*)$".replace('%', ".*").as_str());
    let mt = find_at(&r, "foobar", 0).unwrap().unwrap();
    assert_eq!(mt.groups[0], Some((1, 4)));
}

#[test]
fn budget_does_not_hang() {
    let _ = is_match(&re("(a*)*b"), &"a".repeat(24));
    let _ = is_match(&re("(a|aa)+$"), &format!("{}b", "a".repeat(60)));
    let (p, s) = (re("a"), ['a']);
    let mut vm = Vm { p: &p.prog, s: &s, slots: vec![UNSET; p.prog.nslots], steps: STEP_LIMIT, best: Some((1, vec![])), longest: true, target: None };
    assert_eq!(vm.run(0, 0, None), Err(E_TOOBIG));
    let deep = format!("{}a{}", "(?=".repeat(200), ")".repeat(200));
    assert!(match is_match(&re(&deep), "a") { Ok(true) => true, Err(e) => e.sqlstate.code() == "2201B", _ => false });
}

#[test]
fn sql_functions() {
    call(|ctx| {
        let f = |name: &str, nargs: u16| -> &'static BuiltinProc {
            crate::catalog_data::PROCS
                .iter()
                .find(|p| p.name == name && p.nargs == nargs && p.module == crate::catalog_data::ImplModule::Regex)
                .unwrap()
        };
        let scalar = |p: &'static BuiltinProc, args: &[Datum]| -> Result<Datum> {
            match lookup(p).unwrap() {
                FuncImpl::Scalar(fp) => fp(args, ctx),
                _ => panic!("not scalar"),
            }
        };
        let set = |p: &'static BuiltinProc, args: &[Datum]| -> Result<Vec<Datum>> {
            match lookup(p).unwrap() {
                FuncImpl::Set(fp) => fp(args, ctx)?.collect(),
                _ => panic!("not set"),
            }
        };
        // replace
        let r = scalar(f("regexp_replace", 4), &[t("foo"), t("o"), t("0"), t("g")]).unwrap();
        assert_eq!(r, t("f00"));
        let r = scalar(f("regexp_replace", 3), &[t("foo bar"), t("o"), t("0")]).unwrap();
        assert_eq!(r, t("f0o bar"));
        let e = scalar(f("regexp_replace", 4), &[t("foo bar"), t("o"), t("0"), t("z")]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "invalid regular expression option: \"z\"");
        let r = scalar(f("regexp_replace", 3), &[t("hello world"), t("(\\w+) (\\w+)"), t("\\2 \\1 [\\&] \\\\")]).unwrap();
        assert_eq!(r, t("world hello [hello world] \\"));
        let r = scalar(f("regexp_replace", 6), &[t("abcabc"), t("b"), t("X"), Datum::Int4(3), Datum::Int4(1), t("")]).unwrap();
        assert_eq!(r, t("abcaXc"));
        let r = scalar(f("regexp_replace", 5), &[t("aaa"), t("a"), t("b"), Datum::Int4(1), Datum::Int4(0)]).unwrap();
        assert_eq!(r, t("bbb"));
        let r = scalar(f("regexp_replace", 3), &[t("abc"), t(""), t("-")]).unwrap();
        assert_eq!(r, t("-abc"));
        let r = scalar(f("regexp_replace", 4), &[t("abc"), t(""), t("-"), t("g")]).unwrap();
        assert_eq!(r, t("-a-b-c-"));
        // match
        let r = scalar(f("regexp_match", 2), &[t("foobarbequebaz"), t("(bar)(beque)")]).unwrap();
        assert_eq!(arr(&r), vec![s("bar"), s("beque")]);
        let r = scalar(f("regexp_match", 2), &[t("foobarbequebaz"), t("bar.*que")]).unwrap();
        assert_eq!(arr(&r), vec![s("barbeque")]);
        let r = scalar(f("regexp_match", 2), &[t("foo"), t("x")]).unwrap();
        assert!(r.is_null());
        let e = scalar(f("regexp_match", 3), &[t("foo"), t("x"), t("g")]).unwrap_err();
        assert_eq!(e.message, "regexp_match() does not support the \"global\" option");
        assert_eq!(e.hint.as_deref(), Some("Use the regexp_matches function instead."));
        // matches
        let rows = set(f("regexp_matches", 3), &[t("foobarbequebazilbarfbonk"), t("(b[^b]+)(b[^b]+)"), t("g")]).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(arr(&rows[0]), vec![s("bar"), s("beque")]);
        assert_eq!(arr(&rows[1]), vec![s("bazil"), s("barf")]);
        let rows = set(f("regexp_matches", 2), &[t("abab"), t("ab")]).unwrap();
        assert_eq!(rows.len(), 1);
        // split
        let r = scalar(f("regexp_split_to_array", 2), &[t("hello world"), t("\\s+")]).unwrap();
        assert_eq!(arr(&r), vec![s("hello"), s("world")]);
        let r = scalar(f("regexp_split_to_array", 2), &[t("abc"), t("")]).unwrap();
        assert_eq!(arr(&r), vec![s("a"), s("b"), s("c")]);
        let rows = set(f("regexp_split_to_table", 2), &[t("a,b,,c"), t(",")]).unwrap();
        assert_eq!(rows, vec![t("a"), t("b"), t(""), t("c")]);
        // count / instr / like / substr
        assert_eq!(scalar(f("regexp_count", 2), &[t("ABCABCABC"), t("A")]).unwrap(), Datum::Int4(3));
        assert_eq!(scalar(f("regexp_count", 3), &[t("ABCABCABC"), t("A"), Datum::Int4(2)]).unwrap(), Datum::Int4(2));
        assert_eq!(scalar(f("regexp_instr", 2), &[t("abcabc"), t("c")]).unwrap(), Datum::Int4(3));
        assert_eq!(scalar(f("regexp_instr", 4), &[t("abcabc"), t("c"), Datum::Int4(1), Datum::Int4(2)]).unwrap(), Datum::Int4(6));
        assert_eq!(scalar(f("regexp_like", 2), &[t("abc"), t("B")]).unwrap(), Datum::Bool(false));
        assert_eq!(scalar(f("regexp_like", 3), &[t("abc"), t("B"), t("i")]).unwrap(), Datum::Bool(true));
        assert_eq!(scalar(f("regexp_substr", 2), &[t("foobar"), t("o+")]).unwrap(), t("oo"));
        assert!(scalar(f("regexp_substr", 2), &[t("foobar"), t("x")]).unwrap().is_null());
        // substring
        let sub = crate::catalog_data::builtin_proc(2073).unwrap();
        assert_eq!(scalar(sub, &[t("foobar"), t("o.b")]).unwrap(), t("oob"));
        assert_eq!(scalar(sub, &[t("foobar"), t("o(.)b")]).unwrap(), t("o"));
        assert!(scalar(sub, &[t("foobar"), t("zzz")]).unwrap().is_null());
        // operators
        let eq = crate::catalog_data::builtin_proc(1254).unwrap();
        assert_eq!(scalar(eq, &[t("abc"), t("b")]).unwrap(), Datum::Bool(true));
        let e = scalar(eq, &[t("abc"), t("(")]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "2201B");
        assert_eq!(e.message, "invalid regular expression: parentheses () not balanced");
        let ic = crate::catalog_data::builtin_proc(1238).unwrap();
        assert_eq!(scalar(ic, &[t("abc"), t("B")]).unwrap(), Datum::Bool(true));
    });
}

#[test]
fn raw_byte_regexp_replace_matches_pg18() {
    let enc = encode_raw_bytes;
    let flags = RegexFlags::default();
    // truncated trailing byte: does not match '^caf(.)$', preserved in bytes (output strips it to 'caf')
    let trunc = enc(b"caf\xc3");
    assert_eq!(replace_core(&trunc, "^caf(.)$", "\\1", flags, 0, 1).unwrap(), trunc);
    // NUL stops pg_utf2wchar_with_len: '^caf(.)$' matches 'é' and drops '\x00dcba'
    let with_nul = enc(b"caf\xc3\xa9\x00dcba");
    assert_eq!(replace_core(&with_nul, "^caf(.)$", "\\1", flags, 0, 1).unwrap(), "é");
    // NUL inside multibyte char: 0xc3 0x00 is one wchar (0x00c0), captured bytes are raw \xc3\x00
    let trunc_nul = enc(b"caf\xc3\x00dcba");
    assert_eq!(replace_core(&trunc_nul, "^caf(.)dcba$", "\\1", flags, 0, 1).unwrap(), enc(b"\xc3\x00"));
}
