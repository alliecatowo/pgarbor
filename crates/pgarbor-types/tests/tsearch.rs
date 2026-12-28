//! Text search behavior the recorded cases do not cover. Expected values come from PostgreSQL 18.6.
use pgarbor_types::tslex::parser::parse as parse_res;

fn parse(input: &str) -> Vec<pgarbor_types::tslex::Token<'_>> {
    parse_res(input).unwrap()
}

fn tokens(input: &str) -> String {
    parse(input).iter().map(|t| format!("{}:[{}]", t.kind, t.text)).collect::<Vec<_>>().join(" ")
}

#[test]
fn parser_path_and_number_boundaries() {
    assert_eq!(tokens("./x.sh"), "19:[./x.sh]");
    assert_eq!(tokens("~/x"), "19:[~/x]");
    assert_eq!(tokens("a..b"), "1:[a] 12:[..] 1:[b]");
    assert_eq!(tokens("..-1"), "12:[..] 21:[-1]");
    assert_eq!(tokens("1.a"), "22:[1] 12:[.] 1:[a]");
    assert_eq!(tokens("１２３"), "2:[１２３]");
}

#[test]
fn parser_url_paths_take_brackets_and_quotes() {
    assert_eq!(
        tokens("https://example.com/?tags[]=a"),
        "14:[https://] 5:[example.com/?tags[]=a] 6:[example.com] 18:[/?tags[]=a]"
    );
    assert_eq!(tokens("x.io/a'[b"), "5:[x.io/a'[b] 6:[x.io] 18:[/a'[b]");
    for stop in ['"', '<', '>', '\\', '^', '`', '{', '|', '}'] {
        let parsed = tokens(&format!("x.io/a{stop}b"));
        assert!(parsed.starts_with("5:[x.io/a] 6:[x.io] 18:[/a] "), "{parsed}");
    }
}

#[test]
fn parser_does_not_index_script_and_style_bodies() {
    assert_eq!(
        tokens("<script>a &amp; -1 http://x.com/y <1 b<i>c"),
        "13:[<script>] 12:[a &amp; -1 http://x.com/y ] 12:[<1 b] 13:[<i>] 12:[c]"
    );
    assert_eq!(tokens("<STYLE type='x'>a</Style>b"), "13:[<STYLE type='x'>] 12:[a] 13:[</Style>] 1:[b]");
    // The name decides even when the tag is never closed.
    assert_eq!(tokens("<script x <b> y"), "12:[<script x ] 13:[<b>] 12:[ y]");
    assert_eq!(tokens("<script> a </script x"), "13:[<script>] 12:[ a ] 12:[<] 19:[/script] 12:[ ] 1:[x]");
    // A self-closed form neither starts nor ends an ignored element.
    assert_eq!(tokens("<script/>a"), "13:[<script/>] 1:[a]");
    assert_eq!(tokens("<script></script/>a"), "13:[<script>] 13:[</script/>] 12:[a]");
    assert_eq!(tokens("<scripts>a"), "13:[<scripts>] 1:[a]");
}

#[test]
fn tsquery_parentheses_do_not_consume_tree_nodes() {
    use pgarbor_types::tsearch::TsQuery;
    let text = format!("{}(a)", "(a)&".repeat(1499));
    let query = TsQuery::parse(&text).unwrap();
    assert_eq!(query.numnode(), 2999);
    assert_eq!(TsQuery::parse("a <-2> b").unwrap_err().sqlstate.code(), "42601");
}

#[test]
fn tsvector_position_limit_and_binary_validation() {
    use pgarbor_types::tsearch::TsVector;
    let positions: Vec<_> = (1..=256).map(|p| p.to_string()).collect();
    let vector = TsVector::parse(&format!("a:{}", positions.join(","))).unwrap();
    assert_eq!(vector.lexemes()[0].positions.len(), 256);
    assert_eq!(TsVector::recv(&vector.send()), Some(vector));
    let mut malformed = TsVector::parse("a:1").unwrap().send();
    let last = malformed.len() - 1;
    malformed[last] = 0;
    assert!(TsVector::recv(&malformed).is_none());
}

#[test]
fn tsvector_binary_input_rejects_an_empty_lexeme() {
    use pgarbor_types::context::{IoConfig, IoCtx};
    use pgarbor_types::{io, registry, TypeId};
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    // One lexeme, the empty string, with no positions.
    let error = io::recv(&ctx, TypeId::of(3614), &[0, 0, 0, 1, 0, 0, 0]).unwrap_err();
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("XX000", "invalid tsvector: empty lexeme"));
}

#[test]
fn repeated_rank_predicates_share_their_occurrences() {
    use pgarbor_types::tsearch::{TsQuery, TsVector, rank::{rank_cd, DEFAULT_WEIGHTS}};
    let vector = TsVector::parse("aa:1,2,3 ab:4A,5 ac:6").unwrap();
    let once = TsQuery::parse("a:*").unwrap();
    let repeated = TsQuery::parse(&format!("{}a:*", "a:* | ".repeat(99))).unwrap();
    assert_eq!(rank_cd(&DEFAULT_WEIGHTS, &vector, &once, 0), rank_cd(&DEFAULT_WEIGHTS, &vector, &repeated, 0));
    let negated = TsQuery::parse("a & !b").unwrap();
    let vector = TsVector::parse("b:1 a:2").unwrap();
    assert_eq!(rank_cd(&DEFAULT_WEIGHTS, &vector, &negated, 0), 0.0);
}

#[test]
fn tsvector_concat_stops_appending_at_the_limits() {
    use pgarbor_types::tsearch::TsVector;
    let concat = |a: &str, b: &str| {
        let parse = |v: &str| TsVector::parse(v).unwrap();
        parse(a).concat(&parse(b)).unwrap()
    };
    for (a, b, expected) in [
        ("a:16383", "a:1A", "a:16383"),
        ("a:16382", "a:1A,2B", "a:16382,16383A"),
        ("a:5 b:16383", "a:1A b:3C c:2", "a:5,16383A b:16383 c:16383"),
        ("x:16000", "y:1000A,2000", "x:16000 y:16383A"),
        ("x:16383", "y:5A,9 z", "x:16383 y:16383A z"),
    ] {
        assert_eq!(concat(a, b), TsVector::parse(expected).unwrap(), "{a} || {b}");
    }
    let full: Vec<_> = (1..=255).map(|p| p.to_string()).collect();
    let joined = concat(&format!("a:{}", full.join(",")), "a:1A,2,3");
    assert_eq!(joined, TsVector::parse(&format!("a:{},256A", full.join(","))).unwrap());
}

#[test]
fn unreadable_text_search_values_are_refused_before_storage() {
    use pgarbor_types::tsearch::query::{Node, Operand};
    use pgarbor_types::tsearch::vector::Lexeme;
    use pgarbor_types::tsearch::{TsQuery, TsVector};
    use pgarbor_common::SqlState;
    use pgarbor_types::{tuple, Datum};

    let nul = SqlState::CHARACTER_NOT_IN_REPERTOIRE;
    assert_eq!(TsVector::parse("a\0b").unwrap_err().sqlstate, nul);
    assert_eq!(TsVector::parse("'a\0b':1").unwrap_err().sqlstate, nul);
    assert_eq!(TsQuery::parse("x & a\0b").unwrap_err().sqlstate, nul);
    let lexeme = |word: &str, positions| Lexeme { word: word.into(), positions };
    assert_eq!(TsVector::from_lexemes(vec![lexeme("a\0b", vec![])]).unwrap_err().sqlstate, nul);
    assert!(TsVector::from_lexemes(vec![lexeme("a", vec![0])]).is_err());

    let query = |word: String, weight| {
        let root = Some(Node::Val(Operand { word, weight, prefix: false }));
        Datum::TsQuery(Box::new(TsQuery { root }))
    };
    let mut out = vec![7];
    assert_eq!(tuple::encode_value(&query("a\0b".into(), 0), &mut out).unwrap_err().sqlstate, nul);
    assert!(tuple::encode_value(&query("a".into(), 16), &mut out).is_err());
    assert!(tuple::encode_value(&query("a".repeat(2048), 0), &mut out).is_err());
    assert_eq!(out, [7]);
    assert!(tuple::encode_row(&[query("a\0b".into(), 0)]).is_err());
    let stored = query("a".into(), 15);
    assert_eq!(tuple::decode_row(&tuple::encode_row(std::slice::from_ref(&stored)).unwrap()).unwrap(), [stored]);
}

#[test]
fn phrase_distance_limit_is_enforced_before_storage() {
    use pgarbor_common::SqlState;
    use pgarbor_types::tsearch::query::{Node, Operand};
    use pgarbor_types::tsearch::TsQuery;
    use pgarbor_types::{tuple, Datum};

    let word = |w: &str| Node::Val(Operand { word: w.into(), weight: 0, prefix: false });
    // Nested so that the check must walk the whole tree.
    let query = |distance| {
        let root = Some(Node::negate(Node::and(word("x"), Node::phrase(word("a"), word("b"), distance))));
        Datum::TsQuery(Box::new(TsQuery { root }))
    };
    let row = tuple::encode_row(&[query(16384)]).unwrap();
    assert_eq!(tuple::decode_row(&row).unwrap(), [query(16384)]);
    let mut out = Vec::new();
    let error = tuple::encode_value(&query(16385), &mut out).unwrap_err();
    assert_eq!(error.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert!(out.is_empty());
}

#[test]
fn a_long_first_part_of_a_hyphenated_word_is_scanned_once() {
    // Rescanning the digit-heavy first part for each of the later parts takes billions of steps.
    let parts = 50_000;
    let input = format!("{}a{}", "1".repeat(parts), "-b".repeat(parts));
    let tokens = parse(&input);
    // The whole word, then each part, with a blank before every part after the first.
    assert_eq!(tokens.len(), 1 + (parts + 1) + parts);
    assert_eq!(tokens[0].text, input);
}

#[test]
fn rejected_email_and_host_chains_are_scanned_once() {
    assert_eq!(tokens("a_a@ 1.1_1.1"), "1:[a] 12:[_] 1:[a] 12:[@ ] 20:[1.1] 12:[_] 20:[1.1]");
    // A chain that does end in an address is still found from the word that reaches it.
    assert_eq!(tokens("a_b@x.com"), "4:[a_b@x.com]");
    assert_eq!(tokens("x_a.b_c.de"), "6:[x_a.b_c.de]");
    // Rescanning the rest of the chain from each word takes billions of steps.
    let words = 200_000;
    for (unit, per_unit) in [("a_", 2), ("1.1_", 2), ("a-1-", 3)] {
        assert_eq!(parse(&unit.repeat(words)).len(), per_unit * words, "{unit}");
    }
    // The same for a long domain after an `@` that every word of the local part reaches.
    let input = format!("{}a@{}a", "a_".repeat(words), "b_".repeat(words));
    assert_eq!(parse(&input).len(), 4 * words + 3);
}

#[test]
fn unclosed_comment_openers_are_scanned_once() {
    assert_eq!(tokens("<!--x <!--y"), "12:[<!] 12:[-] 12:[-] 1:[x] 12:[ ] 12:[<!] 12:[-] 12:[-] 1:[y]");
    assert_eq!(tokens("<!--a--><!--b"), "13:[<!--a-->] 12:[<!] 12:[-] 12:[-] 1:[b]");
    // Searching the rest of the input from each opener takes billions of steps.
    let openers = 200_000;
    assert_eq!(parse(&"<!--".repeat(openers)).len(), 3 * openers);
    // Inside a script element the openers are blank text.
    let input = format!("<script>{}", "<!--".repeat(openers));
    assert_eq!(parse(&input).len(), 1 + openers);
}

#[test]
fn non_ascii_word_characters_follow_the_server_locale() {
    // A supplementary-plane digit joins a word without making it a `numword`.
    assert_eq!(tokens("x\u{104A0}y"), "2:[x\u{104A0}y]");
    assert_eq!(tokens("\u{1D7CE}"), "2:[\u{1D7CE}]");
    assert_eq!(tokens("12\u{104A0}"), "3:[12\u{104A0}]");
    assert_eq!(
        tokens("\u{104A0}-\u{104A0}"),
        "17:[\u{104A0}-\u{104A0}] 10:[\u{104A0}] 12:[-] 10:[\u{104A0}]"
    );
    // A combining mark continues a word but starts neither a word nor a hyphenated part.
    assert_eq!(tokens("\u{300}ab"), "12:[\u{300}] 1:[ab]");
    assert_eq!(tokens("ab-\u{300}cd"), "1:[ab] 12:[-\u{300}] 1:[cd]");
    assert_eq!(tokens("12\u{300}"), "3:[12\u{300}]");
}
