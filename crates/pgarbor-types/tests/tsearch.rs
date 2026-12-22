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
