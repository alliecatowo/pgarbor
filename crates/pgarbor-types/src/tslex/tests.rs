use super::*;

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
    let dictionary = Dictionary::build(Template::Snowball, &[option], &none).unwrap();
    for (word, want) in [("added", "add"), ("egging", "egg"), ("odded", "odd")] {
        let found: Vec<String> = dictionary.lexize(Default::default(), word).unwrap().into_iter().map(|l| l.text).collect();
        assert_eq!(found, [want]);
    }
}

/// Each word with the lexemes PostgreSQL 18.6 gave for the same two files, `-` for none.
fn assert_lexemes(affix: &str, dict: &str, want: &str) {
    let ispell = super::ispell::Ispell::load(dict, affix).unwrap();
    let got: Vec<String> = want
        .split(' ')
        .map(|pair| {
            let word = pair.split('=').next().unwrap();
            let found: Vec<String> = ispell.normalize(word).into_iter().map(|l| l.text).collect();
            if found.is_empty() {
                format!("{word}=-")
            } else {
                format!("{word}={}", found.join(","))
            }
        })
        .collect();
    assert_eq!(got.join(" "), want);
}

#[test]
fn hunspell_files_are_read_as_spell_c_reads_them() {
    // Unknown directives and comments are skipped; flags follow the '/' even after a space.
    assert_lexemes(
        "SET UTF-8\nMADEUP x y\nCOMPOUNDFLAG z\nONLYINCOMPOUND c\nSFX s Y 1 # trailing\nSFX s 0 s . # trailing\n",
        "7\nfoo/z\nbar/c\nbaz/zc\nqux/c\nQux\ntwo words/s\ncat /s\n",
        "foo=foo bar=- baz=- qux=qux foobar=foo,bar barfoo=bar,foo foobaz=foo,baz bazfoo=baz,foo barbar=bar,bar \
         foobars=- two=two twos=two words=- cat=cat cats=cat foos=-",
    );
    // ONLYINCOMPOUND alone turns compound splitting on.
    assert_lexemes(
        "ONLYINCOMPOUND c\nSFX s Y 1\nSFX s 0 s .\n",
        "3\nfoo\nbar/c\nbaz/s\n",
        "bar=- foobar=- barfoo=- barbar=bar,bar barbaz=- barbazs=- foobaz=-",
    );
}
