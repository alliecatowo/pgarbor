use super::*;

fn lquery(s: &str) -> String {
    Lquery::parse(s).expect("parses").to_text()
}

fn message(e: PgError) -> String {
    format!("{}|{}", e.message, e.detail.as_deref().unwrap_or_default())
}

#[test]
fn path_syntax() {
    assert!(parse_ltree("a.b-c.d_e").is_ok() && parse_ltree("").is_ok());
    assert_eq!(message(parse_ltree("a..b").unwrap_err()), "ltree syntax error at character 3|");
    assert_eq!(message(parse_ltree("a.").unwrap_err()), "ltree syntax error|Unexpected end of input.");
}

#[test]
fn repetition_ranges() {
    let matches = |query: &str, path: &str| Lquery::parse(query).expect("parses").matches(path);
    for (query, path, wanted) in [
        ("a.*{1,2}.b", "a.x.b", true),
        ("a.*{1,2}.b", "a.b", false),
        ("a.*{1,2}.b", "a.x.x.x.b", false),
        ("*.a{2,3}.b", "a.x.a.a.b", true),
        ("*.a{2,3}.b", "a.a.x.a.b", false),
    ] {
        assert_eq!(matches(query, path), wanted, "{query} {path}");
    }
    // The longest path: each level takes time in proportion to it, not to its square.
    let long = vec!["a"; MAX_LEVELS].join(".");
    assert!(!matches("z.*", &long));
    assert!(matches("a.*", &long) && matches("*.a", &long) && !matches("a.*.z", &long));
}

#[test]
fn query_text() {
    assert_eq!(lquery("a.*{2,5}.!b|c@*%.d{,3}.e{1,}.*{,}.*{0}.*.*{3}"), "a.*{2,5}.!b|c%@*.d{,3}.e{1,}.*.*{0}.*.*{3}");
    assert_eq!(lquery("a{,}"), "a{,}");
    for (query, wanted) in [
        ("", "lquery syntax error|Unexpected end of input."),
        ("a.*{5,2}", "lquery syntax error|Low limit (5) is greater than high limit (2), at character 7."),
        ("a.*{1,70000}", "lquery syntax error|High limit (70000) exceeds the maximum allowed (65535), at character 7."),
        ("a|", "lquery syntax error|Unexpected end of input."),
        ("!", "lquery syntax error at character 2|Empty labels are not allowed."),
        ("!!a", "lquery syntax error at character 2|"),
        ("a@b", "lquery syntax error at character 3|"),
        ("a.*{x}", "lquery syntax error at character 5|"),
        ("a{1,2,3}", "lquery syntax error at character 6|"),
    ] {
        assert_eq!(message(Lquery::parse(query).unwrap_err()), wanted, "{query}");
    }
}

#[test]
fn query_matching() {
    for (path, query, wanted) in [
        ("a.b.c", "a.!b.c", false),
        ("a.b.c", "*.!d{2}", true),
        ("a.b.c", "!b.*", true),
        ("a.a.a", "a{2}", false),
        ("a.a.a", "a{2,}", true),
        ("foo_barbaz", "foo_bar%", false),
        ("foo_barbaz", "foo_bar%*", true),
        ("Top.Science_Fiction.x", "top@.sci@%.*", false),
    ] {
        assert_eq!(Lquery::parse(query).unwrap().matches(path), wanted, "{path} ~ {query}");
    }
}

/// The longest chains PostgreSQL 18.6 accepts, with the lengths it prints for 5000 terms.
#[test]
fn long_flat_search_chains_need_no_deep_stack() {
    let small = std::thread::Builder::new().stack_size(1 << 20).spawn(|| {
        for (operator, length) in [("&", 19997), ("|", 39989)] {
            let chain = |terms: usize| format!("a{}", format!("{operator}a").repeat(terms - 1));
            assert_eq!(Ltxtquery::parse(&chain(5000)).unwrap().to_text().len(), length);
            let query = Ltxtquery::parse(&chain(32768)).unwrap();
            assert!(query.matches("a"));
            assert!(!query.matches("b"));
            assert_eq!(query.clone(), query);
            assert!(!query.to_text().is_empty());
            assert_eq!(Ltxtquery::parse(&chain(32769)).unwrap_err().message, "value is too big");
        }
    });
    small.expect("thread").join().expect("no overflow");
}

#[test]
fn search_text() {
    for (query, wanted) in [
        ("a & b|!(c@ | d*%)", "a & b | !( c@ | d%* )"),
        ("!a & !!b", "!a & !( !b )"),
        ("a|b&c|d", "( a | b & c ) | d"),
        ("!(a&b)", "!( a & b )"),
        ("a|b|c", "( a | b ) | c"),
        ("(a|b)|c|(d|e)", "( ( a | b ) | c ) | ( d | e )"),
        ("a|(b|c)", "a | ( b | c )"),
        ("(a&b)&c&(d&e)", "a & b & c & d & e"),
        ("!(a|b|c)&d|e&f&g", "!( ( a | b ) | c ) & d | e & f & g"),
        ("((a|b))|(c)|d", "( ( a | b ) | c ) | d"),
    ] {
        assert_eq!(Ltxtquery::parse(query).unwrap().to_text(), wanted);
    }
    assert_eq!(Ltxtquery::parse("(a").unwrap_err().message, "syntax error");
    assert_eq!(Ltxtquery::parse("a &").unwrap_err().message, "operand syntax error");
    assert_eq!(Ltxtquery::parse("a@b").unwrap_err().message, "modifiers syntax error");
}

#[test]
fn sort_keys_order_like_the_comparison() {
    let paths = ["", "a", "a.b", "a.b.c", "a.c", "ab", "a-b", "b"];
    for a in paths {
        for b in paths {
            assert_eq!(sort_key(a).cmp(&sort_key(b)), compare(a, b), "{a} {b}");
        }
    }
}
