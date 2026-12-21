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
