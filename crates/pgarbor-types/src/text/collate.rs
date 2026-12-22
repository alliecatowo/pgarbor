//! Pattern matching under a nondeterministic ICU collation. Strings are compared by ICU4X, whose root
//! data and tailorings are those of CLDR, like the ICU library PostgreSQL uses.
use std::collections::HashMap;
use std::cmp::Ordering;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, MaxVariable, Strength};
use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;
use pgarbor_common::{PgError, Result};

use super::like::escape_end_error;

/// An open ICU collation.
pub struct IcuCollator {
    collator: CollatorBorrowed<'static>,
}

impl IcuCollator {
    /// Open the collation of a language tag, with the collation settings in its `-u-` extension.
    pub fn open(tag: &str) -> Result<IcuCollator> {
        let locale = Locale::try_from_str(tag).map_err(|_| unsupported(tag))?;
        let mut options = CollatorOptions::default();
        for (key, value) in locale.extensions.unicode.keywords.iter() {
            let value = value.to_string();
            match (key.as_str(), value.as_str()) {
                ("ks", "level1") => options.strength = Some(Strength::Primary),
                ("ks", "level2") => options.strength = Some(Strength::Secondary),
                ("ks", "level3") => options.strength = Some(Strength::Tertiary),
                ("ks", "level4") => options.strength = Some(Strength::Quaternary),
                ("ks", "identic") => options.strength = Some(Strength::Identical),
                ("ka", "noignore") => options.alternate_handling = Some(AlternateHandling::NonIgnorable),
                ("ka", "shifted") => options.alternate_handling = Some(AlternateHandling::Shifted),
                ("kv", "space") => options.max_variable = Some(MaxVariable::Space),
                ("kv", "punct") => options.max_variable = Some(MaxVariable::Punctuation),
                ("kv", "symbol") => options.max_variable = Some(MaxVariable::Symbol),
                ("kv", "currency") => options.max_variable = Some(MaxVariable::Currency),
                ("kc", "" | "true") => options.case_level = Some(CaseLevel::On),
                ("kc", "false") => options.case_level = Some(CaseLevel::Off),
                // Read from the locale by the collator itself.
                ("kn", "" | "true" | "false") | ("kf", "upper" | "lower" | "false") | ("co", _) => {}
                // Canonically equivalent strings always compare equal here.
                ("kk", "" | "true" | "false") | ("kb", "false") => {}
                ("ks" | "ka" | "kv" | "kc" | "kn" | "kf" | "kk" | "kb" | "kh" | "kr" | "vt", _) => return Err(unsupported(tag)),
                // Not a collation setting.
                _ => {}
            }
        }
        let collator = Collator::try_new((&locale).into(), options).map_err(|_| unsupported(tag))?;
        Ok(IcuCollator { collator })
    }

    pub fn equal(&self, a: &str, b: &str) -> bool {
        self.collator.compare(a, b) == Ordering::Equal
    }

    /// `text LIKE pattern` (PostgreSQL's rules for nondeterministic collations): `_` is one character and `%`
    /// any number of them whatever the collation ignores, and each part of the pattern between wildcards
    /// matches a substring that the collation calls equal.
    pub fn like(&self, text: &str, pattern: &str) -> Result<bool> {
        Ok(self.matches(text, pattern, &mut Decided::new())? == Match::Yes)
    }

    /// Every split of the text between wildcards comes back to the same pairs of suffixes, so each pair is
    /// decided once: without that, the time grows exponentially with the number of `%`.
    fn matches(&self, text: &str, pattern: &str, decided: &mut Decided) -> Result<Match> {
        let suffixes = (text.len(), pattern.len());
        if let Some(&known) = decided.get(&suffixes) {
            return Ok(known);
        }
        let result = self.matches_undecided(text, pattern, decided)?;
        decided.insert(suffixes, result);
        Ok(result)
    }

    fn matches_undecided(&self, mut text: &str, mut pattern: &str, decided: &mut Decided) -> Result<Match> {
        // Every part of the pattern recurses (PG `check_stack_depth` in `GenericMatchText`).
        pgarbor_common::stack::check()?;
        if pattern == "%" {
            return Ok(Match::Yes);
        }
        while !text.is_empty() && !pattern.is_empty() {
            if let Some(rest) = pattern.strip_prefix('_') {
                text = after_first(text);
                pattern = rest;
            } else if pattern.starts_with('%') {
                return self.matches_after_percent(text, pattern, decided);
            } else {
                return self.matches_literal(text, pattern, decided);
            }
        }
        if !text.is_empty() {
            return Ok(Match::No);
        }
        let only_percent = pattern.bytes().all(|b| b == b'%');
        Ok(if only_percent { Match::Yes } else { Match::TextTooShort })
    }

    /// `pattern` starts with `%`.
    fn matches_after_percent(&self, mut text: &str, mut pattern: &str, decided: &mut Decided) -> Result<Match> {
        loop {
            if let Some(rest) = pattern.strip_prefix('%') {
                pattern = rest;
            } else if let Some(rest) = pattern.strip_prefix('_') {
                if text.is_empty() {
                    return Ok(Match::TextTooShort);
                }
                text = after_first(text);
                pattern = rest;
            } else {
                break;
            }
        }
        if pattern.is_empty() {
            return Ok(Match::Yes);
        }
        if pattern == "\\" {
            return Err(escape_end_error());
        }
        while !text.is_empty() {
            match self.matches(text, pattern, decided)? {
                Match::No => text = after_first(text),
                settled => return Ok(settled),
            }
        }
        Ok(Match::TextTooShort)
    }

    /// `pattern` starts with a part without wildcards: try every prefix of `text` that equals it. A longer
    /// prefix may be equal too (a combining mark may follow), so the rest is matched for each of them.
    fn matches_literal(&self, text: &str, pattern: &str, decided: &mut Decided) -> Result<Match> {
        let (literal, rest) = split_literal(pattern)?;
        if rest.is_empty() {
            return Ok(if self.equal(&literal, text) { Match::Yes } else { Match::No });
        }
        let ends = text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len()));
        for end in ends {
            if self.equal(&literal, &text[..end]) && self.matches(&text[end..], rest, decided)? == Match::Yes {
                return Ok(Match::Yes);
            }
        }
        Ok(Match::No)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    Yes,
    No,
    /// No match, and none is possible for a later start in the text either.
    TextTooShort,
}

/// What is already known of a LIKE, by the byte lengths of the remaining text and pattern.
type Decided = HashMap<(usize, usize), Match>;

fn after_first(text: &str) -> &str {
    let mut chars = text.chars();
    chars.next();
    chars.as_str()
}

/// The part of `pattern` before its first wildcard, without escapes, and what follows it.
fn split_literal(pattern: &str) -> Result<(String, &str)> {
    let mut literal = String::new();
    let mut chars = pattern.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '%' | '_' => return Ok((literal, &pattern[i..])),
            '\\' => match chars.next() {
                Some((_, escaped)) => literal.push(escaped),
                None => return Err(escape_end_error()),
            },
            _ => literal.push(c),
        }
    }
    Ok((literal, ""))
}

fn unsupported(tag: &str) -> PgError {
    PgError::unimplemented("SQL-14", format!("ICU locale \"{tag}\" in comparisons"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn like(tag: &str, text: &str, pattern: &str) -> bool {
        IcuCollator::open(tag).and_then(|c| c.like(text, pattern)).expect("matches")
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
}
