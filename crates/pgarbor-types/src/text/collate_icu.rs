//! `IcuCollator` and custom ICU rule tailoring/LIKE matching helpers for `text::collate`.
use super::super::icu_rules::{self, RuleCheck};
use super::super::like::escape_end_error;
use super::super::tailoring::{PlainKeys, Tailoring};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::convert::Infallible;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, MaxVariable, Strength};
use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;
use pgarbor_common::{PgError, Result, SqlState};

/// An open ICU collation.
pub struct IcuCollator {
    collator: CollatorBorrowed<'static>,
    /// The same collator at primary strength.
    primary: CollatorBorrowed<'static>,
    pub(super) language: String,
    pub(super) custom: Option<Custom>,
}

/// Custom rules and what they are applied with.
pub(super) struct Custom {
    tailoring: Tailoring,
    keys: Keys,
}

impl Custom {
    /// `TextCollation::find` under custom rules, which can give a long string fewer weights than its
    /// prefixes: the tertiary level says which prefixes are worth a sort key.
    pub(super) fn find(&self, text: &str, needle: &str) -> Option<(usize, usize)> {
        let wanted = self.tailoring.sort_key(needle, &self.keys);
        // `primary 01 secondary 01 tertiary`, and no weight has the byte that ends a level.
        let tertiary = wanted.splitn(3, |&b| b == LEVEL_END).nth(2).unwrap_or_default();
        text.char_indices().find_map(|(start, _)| {
            let rest = &text[start..];
            let ends = self.tailoring.prefixes_with_tertiary(rest, tertiary, &self.keys);
            let end = ends.into_iter().rev().find(|&end| self.tailoring.sort_key(&rest[..end], &self.keys) == wanted)?;
            Some((start, start + end))
        })
    }
}

/// The plain collator of a locale at two strengths.
struct Keys {
    secondary: CollatorBorrowed<'static>,
    tertiary: CollatorBorrowed<'static>,
}

impl PlainKeys for Keys {
    fn two_levels(&self, s: &str) -> Vec<u8> {
        collator_key(&self.secondary, s)
    }

    fn three_levels(&self, s: &str) -> Vec<u8> {
        collator_key(&self.tertiary, s)
    }
}

fn collator_key(collator: &CollatorBorrowed<'static>, s: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(s.len() * 2 + 4);
    let written: std::result::Result<(), Infallible> = collator.write_sort_key_to(s, &mut key);
    match written {
        Ok(()) => key,
        Err(never) => match never {},
    }
}

/// Ends a level of a sort key.
const LEVEL_END: u8 = 1;

/// Languages whose standard order is the root one, so that nothing but the rules contracts or expands.
const ROOT_ORDER: &[&str] = &["und", "en", "de", "fr", "it", "nl", "pt"];

impl IcuCollator {
    /// Open the collation of a language tag, with the collation settings in its `-u-` extension.
    pub fn open(tag: &str) -> Result<IcuCollator> {
        let locale = Locale::try_from_str(tag).map_err(|_| unsupported(tag))?;
        check_settings(tag)?;
        let mut options = CollatorOptions::default();
        let mut backwards = None;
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
                ("kk", "" | "true" | "false") => {}
                ("kb", "" | "true") => backwards = Some(true),
                ("kb", "false") => backwards = Some(false),
                ("ks" | "ka" | "kv" | "kc" | "kn" | "kf" | "kk" | "kb" | "kh" | "kr" | "vt", _) => return Err(unsupported(tag)),
                // Not a collation setting.
                _ => {}
            }
        }
        let language = locale.id.language.to_string();
        let region = locale.id.region.map(|r| r.to_string());
        let mut opened = locale.clone();
        // ICU4X takes a backwards second level from the data alone. Canadian French is the root order with it.
        let canadian = language == "fr" && region.as_deref() == Some("CA");
        match backwards {
            Some(true) if ROOT_ORDER.contains(&language.as_str()) => {
                let french = Locale::try_from_str("fr-CA").map_err(|_| unsupported(tag))?;
                opened.id = french.id;
            }
            Some(true) => return Err(unsupported(tag)),
            Some(false) if canadian => opened.id.region = None,
            _ => {}
        }
        let collator = Collator::try_new((&opened).into(), options).map_err(|_| unsupported(tag))?;
        options.strength = Some(Strength::Primary);
        let primary = Collator::try_new((&opened).into(), options).map_err(|_| unsupported(tag))?;
        Ok(IcuCollator { collator, primary, language, custom: None })
    }

    /// [`IcuCollator::open`] with custom rules (`collicurules`).
    pub(super) fn with_rules(tag: &str, rules: Option<&str>) -> Result<IcuCollator> {
        let mut icu = IcuCollator::open(tag)?;
        let Some(rules) = rules else { return Ok(icu) };
        let refuse = |what: &str| PgError::unimplemented("CAT-EXT-04", format!("custom ICU collation rules with {what}"));
        let locale = Locale::try_from_str(tag).map_err(|_| unsupported(tag))?;
        // PostgreSQL opens the collator from the rules of the locale and these, which leaves the settings of the
        // locale behind. `co` selects other rules.
        if locale.extensions.unicode.keywords.iter().any(|(key, _)| key.as_str() == "co") {
            return Err(refuse(&format!("the ICU locale \"{tag}\"")));
        }
        let open = |strength| {
            let mut options = CollatorOptions::default();
            options.strength = Some(strength);
            Collator::try_new((&Locale::from(locale.id.clone())).into(), options).map_err(|_| unsupported(tag))
        };
        if icu_rules::check(rules, false) == RuleCheck::NoTailoring {
            icu.collator = open(Strength::Tertiary)?;
            icu.primary = open(Strength::Primary)?;
            return Ok(icu);
        }
        let region = locale.id.region.map(|r| r.to_string());
        if !ROOT_ORDER.contains(&icu.language.as_str()) || (icu.language == "fr" && region.as_deref() == Some("CA")) {
            return Err(refuse(&format!("the ICU locale \"{tag}\"")));
        }
        let keys = Keys { secondary: open(Strength::Secondary)?, tertiary: open(Strength::Tertiary)? };
        let tailoring = Tailoring::new(&icu_rules::chains(rules).map_err(refuse)?, &keys)?;
        icu.custom = Some(Custom { tailoring, keys });
        Ok(icu)
    }

    /// The primary weights of `s`, as the bytes of a sort key.
    fn primary_weights(&self, s: &str) -> Vec<u8> {
        let mut key = collator_key(&self.primary, s);
        key.truncate(key.iter().position(|&b| b == LEVEL_END).unwrap_or(key.len()));
        key
    }

    /// The most primary weight bytes a string equal to `needle` or a prefix of one can have, without custom
    /// rules.
    pub(super) fn search_limit(&self, needle: &str) -> usize {
        // A contraction of the locale can weigh less than the characters it starts with, by a few bytes.
        const CONTRACTION: usize = 8;
        self.primary_weights(needle).len() + CONTRACTION
    }

    /// The length of a prefix of `text` that outweighs `limit`, at most about a quarter longer than the
    /// shortest one, or of all of `text`. A longer prefix has at least its weights, so no match ends after it.
    pub(super) fn reach(&self, text: &str, limit: usize) -> usize {
        let mut ends = text.char_indices().map(|(i, c)| i + c.len_utf8());
        let (mut taken, mut chars) = (0, 0);
        loop {
            let step = (chars / 4).max(1);
            let Some(end) = ends.by_ref().take(step).last() else { break };
            taken = end;
            if self.primary_weights(&text[..end]).len() > limit {
                break;
            }
            chars += step;
        }
        taken
    }

    pub(super) fn sort_key(&self, s: &str) -> Vec<u8> {
        match &self.custom {
            Some(c) => c.tailoring.sort_key(s, &c.keys),
            None => collator_key(&self.collator, s),
        }
    }

    pub(super) fn compare(&self, a: &str, b: &str) -> Ordering {
        match &self.custom {
            Some(_) => self.sort_key(a).cmp(&self.sort_key(b)),
            None => self.collator.compare(a, b),
        }
    }

    pub fn equal(&self, a: &str, b: &str) -> bool {
        self.compare(a, b) == Ordering::Equal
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

/// What `ucol_open` refuses: a collation setting of a language tag with a value it does not take.
pub fn check_settings(tag: &str) -> Result<()> {
    let Ok(locale) = Locale::try_from_str(tag) else { return Ok(()) };
    for (key, value) in locale.extensions.unicode.keywords.iter() {
        let value = value.to_string();
        let known = match key.as_str() {
            "ks" => matches!(value.as_str(), "level1" | "level2" | "level3" | "level4" | "identic"),
            "ka" => matches!(value.as_str(), "noignore" | "shifted"),
            "kv" => matches!(value.as_str(), "space" | "punct" | "symbol" | "currency"),
            "kf" => matches!(value.as_str(), "upper" | "lower" | "false"),
            "kb" | "kc" | "kh" | "kk" | "kn" => matches!(value.as_str(), "" | "true" | "false"),
            _ => true,
        };
        if !known {
            let message = format!("could not open collator for locale \"{tag}\": U_ILLEGAL_ARGUMENT_ERROR");
            return Err(PgError::new(SqlState::INTERNAL_ERROR, message));
        }
    }
    Ok(())
}

fn unsupported(tag: &str) -> PgError {
    PgError::unimplemented("SQL-14", format!("ICU locale \"{tag}\" in comparisons"))
}
