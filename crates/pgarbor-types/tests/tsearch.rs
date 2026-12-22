//! Text search behavior the recorded cases do not cover. Expected values come from PostgreSQL 18.6.
use pgarbor_types::tsearch::parser::parse;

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
