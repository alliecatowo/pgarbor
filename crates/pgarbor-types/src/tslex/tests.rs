use super::*;
use crate::text::locale::Ctype;

fn tokens(text: &str) -> Vec<(&str, &str)> {
    parse(text).map(|t| t.iter().map(|t| (TOKEN_TYPES[usize::from(t.kind) - 1].0, t.text)).collect()).unwrap_or_default()
}

#[test]
fn hostile_nesting_is_an_error_not_a_stack_overflow() {
    let text = "a@".repeat(5000);
    let _ = parse(&text);
    assert_eq!(tokens("foo@bar.com"), [("email", "foo@bar.com")]);
}

#[test]
fn short_english_stems_keep_their_double_consonant() {
    let option = DictOption { name: "language".into(), value: Some(OptionValue::Text("english".into())) };
    let none = |_: &str| Err(pgarbor_common::PgError::internal("no subdictionary"));
    let dictionary = Dictionary::build(Default::default(), Template::Snowball, &[option], &none).unwrap();
    for (word, want) in [("added", "add"), ("egging", "egg"), ("odded", "odd")] {
        let found: Vec<String> = dictionary.lexize(Default::default(), word).unwrap().into_iter().map(|l| l.text).collect();
        assert_eq!(found, [want]);
    }
}

#[test]
fn thesaurus_rules_are_read_with_the_ctype_of_the_database() {
    let none = |_: &str| Err(pgarbor_common::PgError::internal("no subdictionary"));
    let simple = Dictionary::build(Ctype::Ascii, Template::Simple, &[], &none).unwrap();
    let thesaurus = super::thesaurus::Thesaurus::load(Ctype::Ascii, "\u{c9} : *found", simple).unwrap();
    // In the C locale `É` keeps its case, in the rule as in the text.
    let found = thesaurus.longest(Ctype::Ascii, ["\u{c9}"].into_iter()).expect("rule");
    assert_eq!(found.0, 1);
}
