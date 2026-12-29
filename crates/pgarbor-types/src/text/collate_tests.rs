use super::*;

fn like(tag: &str, text: &str, pattern: &str) -> bool {
    IcuCollator::open(tag).and_then(|c| c.like(text, pattern)).expect("matches")
}

#[test]
fn find_takes_the_longest_match_at_the_first_position() {
    let open = |tag| TextCollation::open(tag, None, false).expect("collator");
    for (tag, text, needle, found) in [
        ("und", "a\u{ad}a\u{ad}-", "a", Some((0, 3))),
        ("und-u-ka-shifted", "xa-b- c", "ab", Some((1, 6))),
        ("und-u-ks-level1", "x\u{e4}bz", "AB", Some((1, 4))),
        ("de-u-co-phonebk-ks-level1", "x\u{e4}z", "ae", Some((1, 3))),
        ("und-u-kn", "a007b", "7", Some((1, 4))),
        ("und-u-kn", "a007b", "a7", Some((0, 4))),
        ("und", "abc", "abcd", None),
        // A needle the collation ignores matches only characters, never the empty string.
        ("und", "a", "\u{ad}", None),
        ("und", "a\u{ad}\u{ad}b", "\u{ad}", Some((1, 5))),
        // Letters outside ASCII, an ignorable run, an expansion and Thai vowels written before their consonant.
        ("und", "x\u{436}\u{438}\u{306}", "\u{439}", Some((3, 7))),
        ("und", "-a\u{ad}\u{ad}\u{ad}\u{ad}\u{ad}\u{ad}\u{ad}\u{ad}\u{ad}-", "a", Some((1, 20))),
        ("und-u-ks-level1", "x\u{df}", "ss", Some((1, 3))),
        ("und-u-ks-level1", "xss", "\u{df}", Some((1, 3))),
        ("und", "x\u{e40}\u{e01}y", "\u{e40}\u{e01}", Some((1, 7))),
    ] {
        assert_eq!(open(tag).find(text, needle), found, "{tag} {text:?} {needle:?}");
    }
    // Every position matches or fails after a few characters, not after all of them.
    let long = "a".repeat(100_000);
    assert_eq!(open("und").split(&long, "a").len(), 100_001);
    assert_eq!(open("und").find(&long, "b"), None);
    // Whatever the letters are.
    for letter in ["\u{e9}", "\u{436}", "\u{4e2d}"] {
        assert_eq!(open("und").find(&letter.repeat(20_000), "z"), None, "{letter}");
    }
}

#[test]
fn find_under_custom_rules_matches_a_search_of_every_substring() {
    let rules = "&b < c &a << x <<< X &d = ch &e < q\u{301}\u{323} &f < abc";
    let open = TextCollation::open("und", Some(rules), false).expect("collator");
    let every = |text: &str, needle: &str| {
        text.char_indices().find_map(|(start, _)| {
            let mut ends = text[start..].char_indices().map(|(i, c)| start + i + c.len_utf8()).collect::<Vec<_>>();
            ends.reverse();
            ends.into_iter().find(|&end| open.compare(&text[start..end], needle).is_eq()).map(|end| (start, end))
        })
    };
    let parts = ["a", "b", "c", "h", "q", "x", "X", "\u{301}", "\u{323}", "\u{ad}", "\u{e9}", "d"];
    let needles = ["a", "ch", "d", "abc", "ab", "q\u{301}\u{323}", "q\u{323}", "\u{e9}", "x", "hd", "\u{ad}"];
    let mut state = 7u64;
    let mut hits = 0;
    for _ in 0..100 {
        let text: String = (0..12)
            .map(|_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                parts[(state >> 33) as usize % parts.len()]
            })
            .collect();
        for needle in needles {
            let expected = every(&text, needle);
            hits += usize::from(expected.is_some());
            assert_eq!(open.find(&text, needle), expected, "{text:?} {needle:?}");
        }
    }
    assert!(hits > 125, "{hits}");
    // A miss costs a few sort keys at each position, not one for every substring.
    assert_eq!(open.find(&"a".repeat(10_000), "z"), None);
    assert_eq!(open.find(&"ch".repeat(10_000), "z"), None);
}

#[test]
fn like_reports_a_pattern_too_deep_for_the_stack() {
    let collator = IcuCollator::open("und-u-ks-level2").expect("collator");
    let error = collator.like(&"ab".repeat(100_000), &"a_".repeat(100_000)).expect_err("too deep");
    assert_eq!(error.message, "stack depth limit exceeded");
}

#[test]
fn like_with_many_wildcards_decides_a_mismatch_without_trying_every_split() {
    let text = "a".repeat(200);
    let pattern = "a%".repeat(20);
    assert!(!like("und-u-ks-level2", &text, &format!("{pattern}b")));
    assert!(like("und-u-ks-level2", &text, &format!("{pattern}A")));
}

// Expected values were taken from PostgreSQL 18.
#[test]
fn like_compares_parts_between_wildcards() {
    let ci = "und-u-ks-level2";
    let punct = "und-u-ka-shifted-ks-level1";
    let accents = "und-u-ks-level1";
    for (tag, text, pattern, expected) in [
        (ci, "AbC", "a%", true),
        (ci, "AbC", "a\\bc", true),
        (ci, "A_C", "a\\_c", true),
        (ci, "foobar", "F%B%R", true),
        (ci, "AbC", "abd", false),
        (punct, ".foo.", "f_o", true),
        (punct, ".foo.", "_oo", false),
        (punct, "", ".", false),
        (punct, ".", "", false),
        (punct, "...", "_", false),
        (punct, "a.", "a_", true),
        (punct, ".foo.", "%.", true),
        (punct, "foo", "foo.%", true),
        (accents, "a\u{308}bc", "\u{e4}_c", true),
        (accents, "x\u{e4}b", "%AB", true),
    ] {
        assert_eq!(like(tag, text, pattern), expected, "{text:?} LIKE {pattern:?} under {tag}");
    }
}

#[test]
fn trailing_escape_and_unknown_settings() {
    let ci = IcuCollator::open("und-u-ks-level2").expect("opens");
    assert!(ci.like("AbC", "abc\\").is_err());
    assert!(ci.like("a", "%\\").is_err());
    assert!(!ci.like("", "\\").expect("text ends first"));
    assert!(IcuCollator::open("und-u-ks-level9").is_err());
    assert!(IcuCollator::open("und-u-kr-latn-digit").is_err());
}

#[test]
fn initcap_titlecases_the_words_of_icu() {
    // PostgreSQL 18.6: initcap(... COLLATE "und-x-icu").
    let root = TextCollation::open("und", None, true).expect("opens");
    for (text, expected) in [
        ("a:b e.f g_h i'j 1abc 1.a \u{fb02}x", "A:B E.f G_h I'j 1abc 1.A Flx"),
        ("\u{2bc}ab \u{2c7}ab (cd) +kl \u{a9}x", "\u{2bc}Ab \u{2c7}Ab (Cd) +Kl \u{a9}X"),
    ] {
        assert_eq!(root.initcap(text).expect("maps"), expected);
    }
}
