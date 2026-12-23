//! `pg_trgm`: how much two strings have in common, by the groups of three characters in their words.

use super::{arg, array_of, boolean, scalar, text, Output, Session};
use crate::datum::Datum;
use crate::oids;
use crate::scalar::float::parse_float8;
use crate::text::encoding::{server_bytes, server_text, UTF8};
use crate::text::locale::DatabaseText;
use pgarbor_common::{PgError, Result, SqlState};
use std::borrow::Cow;

/// Three bytes: the characters themselves when each is one byte, else the start of their hash. Signed, as
/// PostgreSQL's `char` is on the reference platform; the order shows in `show_trgm`.
type Trigram = [i8; 3];

const SIMILARITY: (&str, f64) = ("pg_trgm.similarity_threshold", 0.3);
const WORD: (&str, f64) = ("pg_trgm.word_similarity_threshold", 0.6);
const STRICT_WORD: (&str, f64) = ("pg_trgm.strict_word_similarity_threshold", 0.5);

/// PostgreSQL's "legacy" CRC-32: the table of the reflected polynomial, stepped as if it were not.
fn legacy_crc32(bytes: &[u8]) -> u32 {
    let entry = |i: u32| (0..8).fold(i, |c, _| if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 });
    !bytes.iter().fold(u32::MAX, |crc, b| entry((crc >> 24) ^ u32::from(*b)) ^ (crc << 8))
}

fn trigram(encoding: i32, chars: &[char]) -> Trigram {
    let s: String = chars.iter().collect();
    let bytes = server_bytes(encoding, &s);
    match *bytes {
        [a, b, c] => [a as i8, b as i8, c as i8],
        _ => {
            let [a, b, c, _] = legacy_crc32(&bytes).to_le_bytes();
            [a as i8, b as i8, c as i8]
        }
    }
}

/// A trigram of a string, in the order of the string.
struct Placed {
    trigram: Trigram,
    starts_word: bool,
    ends_word: bool,
}

/// The trigrams of each word of `s`, lower-cased and padded with two spaces before and one after.
fn placed(db: DatabaseText, s: &str) -> Vec<Placed> {
    let mut out = Vec::new();
    for word in s.split(|c: char| !db.lc_ctype.is_alnum(c)).filter(|w| !w.is_empty()) {
        let mut padded = vec![' ', ' '];
        padded.extend(db.ctype.lower(word).chars());
        padded.push(' ');
        let last = padded.len() - 3;
        for (i, w) in padded.windows(3).enumerate() {
            out.push(Placed { trigram: trigram(db.encoding, w), starts_word: i == 0, ends_word: i == last });
        }
    }
    out
}

/// The distinct trigrams of `s`, sorted.
fn distinct(db: DatabaseText, s: &str) -> Vec<Trigram> {
    let mut out: Vec<Trigram> = placed(db, s).into_iter().map(|p| p.trigram).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Shared trigrams over all trigrams.
fn ratio(shared: usize, a: usize, b: usize) -> f32 {
    shared as f32 / (a + b - shared) as f32
}

fn similarity(db: DatabaseText, a: &str, b: &str) -> f32 {
    let (a, b) = (distinct(db, a), distinct(db, b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    ratio(a.iter().filter(|t| b.binary_search(t).is_ok()).count(), a.len(), b.len())
}

/// The greatest similarity between the trigrams of `a` and those of a continuous extent of `b`. With
/// `strict` the extent begins and ends at word boundaries.
fn word_similarity(db: DatabaseText, a: &str, b: &str, strict: bool) -> f32 {
    let wanted = distinct(db, a);
    let extent = placed(db, b);
    // Number the trigrams of `b`, so that equal ones share a number.
    let mut numbers: Vec<Trigram> = extent.iter().map(|p| p.trigram).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let number: Vec<usize> = extent.iter().map(|p| numbers.binary_search(&p.trigram).unwrap_or(0)).collect();
    let is_wanted: Vec<bool> = numbers.iter().map(|t| wanted.binary_search(t).is_ok()).collect();

    // Where each trigram was last seen inside the current extent, which starts at `lower`.
    let mut last_seen: Vec<Option<usize>> = vec![None; numbers.len()];
    let mut lower = strict.then_some(0);
    let (mut shared, mut size) = (0, 0);
    let mut best = 0.0f32;
    for (upper, &t) in number.iter().enumerate() {
        if lower.is_some() || is_wanted[t] {
            if last_seen[t].is_none() {
                size += 1;
                shared += usize::from(is_wanted[t]);
            }
            last_seen[t] = Some(upper);
        }
        // The extent may end here only at a trigram that can improve it.
        if !(if strict { extent[upper].ends_word } else { is_wanted[t] }) {
            continue;
        }
        let first = *lower.get_or_insert_with(|| {
            size = 1;
            upper
        });
        let mut current = ratio(shared, wanted.len(), size);
        let (mut trial_shared, mut trial_size) = (shared, size);
        let mut chosen = first;
        // Try to do better by starting the extent later.
        for start in first..=upper {
            if !strict || extent[start].starts_word {
                let trial = ratio(trial_shared, wanted.len(), trial_size);
                if trial > current {
                    current = trial;
                    (shared, size, chosen) = (trial_shared, trial_size, start);
                }
            }
            let dropped = number[start];
            if last_seen[dropped] == Some(start) {
                trial_size -= 1;
                trial_shared -= usize::from(is_wanted[dropped]);
            }
        }
        best = best.max(current);
        for (start, &dropped) in number.iter().enumerate().take(chosen).skip(first) {
            if last_seen[dropped] == Some(start) {
                last_seen[dropped] = None;
            }
        }
        lower = Some(chosen);
    }
    best
}

/// The value of a threshold setting; its value is only checked here, where the module would load.
fn threshold(session: &Session, (name, default): (&str, f64)) -> Result<f64> {
    match (session.setting)(name) {
        Some(written) => checked_threshold(name, parse_float8(&written)?),
        None => Ok(default),
    }
}

fn checked_threshold(name: &str, value: f64) -> Result<f64> {
    if (0.0..=1.0).contains(&value) {
        return Ok(value);
    }
    Err(PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("{value} is outside the valid range for parameter \"{name}\" (0 .. 1)"),
    ))
}

/// A trigram as `show_trgm` prints it. In a single-byte encoding its bytes are the three characters.
fn shown(encoding: i32, t: &Trigram) -> Result<String> {
    let bytes = t.map(|b| b as u8);
    if encoding != UTF8 {
        return server_text(encoding, &bytes).map(Cow::into_owned);
    }
    if bytes.iter().all(|b| b.is_ascii_alphanumeric() || b.is_ascii_whitespace() || *b == 0x0b) {
        return Ok(bytes.iter().map(|b| char::from(*b)).collect());
    }
    Ok(format!("0x{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2]))
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let db = session.env.database_text();
    let number = |v: f32| scalar(Datum::Float4(v));
    match symbol {
        "show_trgm" => {
            let items = distinct(db, text(args, 0)?).iter().map(|t| shown(db.encoding, t).map(Datum::Text)).collect::<Result<_>>()?;
            return scalar(array_of(oids::TEXT, items));
        }
        "show_limit" => return number(threshold(session, SIMILARITY)? as f32),
        "set_limit" => {
            let Datum::Float4(limit) = arg(args, 0)? else {
                return Err(PgError::internal("extension function argument is not a real number"));
            };
            checked_threshold(SIMILARITY.0, f64::from(*limit))?;
            (session.set_setting)(SIMILARITY.0, &limit.to_string())?;
            return number(*limit);
        }
        "similarity" => return number(similarity(db, text(args, 0)?, text(args, 1)?)),
        "similarity_dist" => return number(1.0 - similarity(db, text(args, 0)?, text(args, 1)?)),
        "similarity_op" => {
            let limit = threshold(session, SIMILARITY)?;
            return boolean(f64::from(similarity(db, text(args, 0)?, text(args, 1)?)) >= limit);
        }
        _ => {}
    }
    let (strict, form) = match symbol.strip_prefix("strict_word_similarity") {
        Some(form) => (true, form),
        None => match symbol.strip_prefix("word_similarity") {
            Some(form) => (false, form),
            None => return Ok(None),
        },
    };
    let (a, b) = (text(args, 0)?, text(args, 1)?);
    match form {
        "" => number(word_similarity(db, a, b, strict)),
        "_op" | "_commutator_op" => {
            let limit = threshold(session, if strict { STRICT_WORD } else { WORD })?;
            let (a, b) = if form == "_op" { (a, b) } else { (b, a) };
            boolean(f64::from(word_similarity(db, a, b, strict)) >= limit)
        }
        "_dist_op" => number(1.0 - word_similarity(db, a, b, strict)),
        "_dist_commutator_op" => number(1.0 - word_similarity(db, b, a, strict)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigrams_of_words() {
        let trigrams = |s: &str| distinct(DatabaseText::default(), s).iter().map(|t| shown(UTF8, t).unwrap()).collect::<Vec<_>>();
        assert_eq!(trigrams("Word, ab"), ["  a", "  w", " ab", " wo", "ab ", "ord", "rd ", "wor"]);
        assert!(trigrams("").is_empty());
        let hashed = ["0xb96f40", "0xd8acd7", "  n", " na", "0x59a8da", "ve "];
        assert_eq!(trigrams("naïve"), hashed);
    }

    #[test]
    fn similarities() {
        assert_eq!(similarity(DatabaseText::default(), "word", "two words"), 0.36363637);
        assert_eq!(word_similarity(DatabaseText::default(), "word", "two words", false), 0.8);
        assert_eq!(word_similarity(DatabaseText::default(), "word", "two words", true), 0.5714286);
        assert_eq!(word_similarity(DatabaseText::default(), "ab cd", "xab cde ab", false), 0.625);
        assert_eq!(word_similarity(DatabaseText::default(), "ab cd", "xab cde ab", true), 0.625);
        assert_eq!(similarity(DatabaseText::default(), "", ""), 0.0);
        assert_eq!(word_similarity(DatabaseText::default(), "", "a", false), 0.0);
    }

    #[test]
    fn words_and_bytes_are_those_of_the_database() {
        // PostgreSQL 18.6, LATIN1 database with lc_ctype C: show_trgm('a\u{e9}b') is {"  a","  b"," a "," b "}.
        let db = DatabaseText { encoding: 8, ctype: crate::text::locale::Ctype::Ascii, lc_ctype: crate::text::locale::Ctype::Ascii, icu: false };
        let got: Vec<String> = distinct(db, "a\u{e9}b").iter().map(|t| shown(db.encoding, t).unwrap()).collect();
        assert_eq!(got, ["  a", "  b", " a ", " b "]);
    }

    /// PG `show_trgm` copies the three bytes of a single-byte encoding into the text (no locale of the
    /// reference container gives such an encoding letters, so no database shows it end to end).
    #[test]
    fn a_trigram_of_a_single_byte_encoding_shows_its_characters() -> Result<()> {
        for (encoding, letter) in [(8, 'é'), (23, 'й')] {
            assert_eq!(shown(encoding, &trigram(encoding, &[' ', ' ', letter]))?, format!("  {letter}"));
        }
        Ok(())
    }
}
