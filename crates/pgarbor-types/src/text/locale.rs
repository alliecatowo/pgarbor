//! What a database and a collation fix for text besides its order: the encoding, and how characters
//! are classified and case-mapped (the `ctype` side of PG's `pg_locale_t`).
use super::funcs::{simple_lower, simple_title, simple_upper};
use pgarbor_pgdata::unicode_data::{DECIMAL_DIGITS, PUNCTUATION, SYMBOLS};
use crate::oids;
use pgarbor_common::Oid;

/// How characters are classified and case-mapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ctype {
    /// `C`, `POSIX`, `ucs_basic`: only ASCII characters have a class or a case.
    Ascii,
    /// `C.UTF-8`: Unicode letters with one-to-one case mappings; digits are `0`-`9` and symbols count as
    /// punctuation, as in POSIX.
    #[default]
    Unicode,
    /// `PG_UNICODE_FAST` and the ICU collations: the Unicode classes as they are, and full case mappings,
    /// which may give several characters for one.
    UnicodeFull,
}

/// What `pg_database` fixes for the text of a database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatabaseText {
    /// `pg_database.encoding`.
    pub encoding: i32,
    /// Of the default collation.
    pub ctype: Ctype,
    /// Of `datctype`, the `LC_CTYPE` of the database: what PostgreSQL classifies characters by where it asks
    /// the C library (`t_isalnum`), whatever the provider of the default collation.
    pub lc_ctype: Ctype,
    /// The default collation is in the order of an ICU locale, not in code point order.
    pub icu: bool,
}

impl Default for DatabaseText {
    fn default() -> DatabaseText {
        DatabaseText { encoding: super::encoding::UTF8, ctype: Ctype::Unicode, lc_ctype: Ctype::Unicode, icu: false }
    }
}

/// The [`Ctype`] of a built-in collation other than `default`; `None` for the others.
pub fn builtin_ctype(collation: Oid) -> Option<Ctype> {
    const POSIX: Oid = 951;
    const UCS_BASIC: Oid = 962;
    const PG_UNICODE_FAST: Oid = 6411;
    match collation {
        oids::C_COLLATION | POSIX | UCS_BASIC => Some(Ctype::Ascii),
        PG_UNICODE_FAST => Some(Ctype::UnicodeFull),
        _ => None,
    }
}

fn within(table: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    let after = table.partition_point(|&(first, _)| first <= c);
    after.checked_sub(1).and_then(|i| table.get(i)).is_some_and(|&(_, last)| c <= last)
}

impl Ctype {
    pub fn is_alpha(self, c: char) -> bool {
        if self == Ctype::Ascii { c.is_ascii_alphabetic() } else { c.is_alphabetic() }
    }

    pub fn is_digit(self, c: char) -> bool {
        c.is_ascii_digit() || (self == Ctype::UnicodeFull && !c.is_ascii() && within(DECIMAL_DIGITS, c))
    }

    pub fn is_alnum(self, c: char) -> bool {
        self.is_alpha(c) || self.is_digit(c)
    }

    pub fn is_punct(self, c: char) -> bool {
        match self {
            _ if self != Ctype::UnicodeFull && c.is_ascii() => c.is_ascii_punctuation(),
            Ctype::Ascii => false,
            Ctype::Unicode => within(PUNCTUATION, c) || within(SYMBOLS, c),
            Ctype::UnicodeFull => within(PUNCTUATION, c),
        }
    }

    pub fn is_space(self, c: char) -> bool {
        // Rust's `is_ascii_whitespace` leaves out the vertical tab.
        if self == Ctype::Ascii { c.is_ascii() && c.is_whitespace() } else { c.is_whitespace() }
    }

    pub fn is_lower(self, c: char) -> bool {
        if self == Ctype::Ascii { c.is_ascii_lowercase() } else { c.is_lowercase() }
    }

    pub fn is_upper(self, c: char) -> bool {
        if self == Ctype::Ascii { c.is_ascii_uppercase() } else { c.is_uppercase() }
    }

    pub fn is_control(self, c: char) -> bool {
        c.is_control() && (self != Ctype::Ascii || c.is_ascii())
    }

    /// The character other than `c` itself that a regular expression may match in its place when case does not
    /// matter.
    pub fn lower_char(self, c: char) -> char {
        match self {
            Ctype::Ascii => c.to_ascii_lowercase(),
            _ => single(c.to_lowercase(), c),
        }
    }

    /// [`lower_char`](Self::lower_char) in the other direction.
    pub fn upper_char(self, c: char) -> char {
        match self {
            Ctype::Ascii => c.to_ascii_uppercase(),
            _ => single(c.to_uppercase(), c),
        }
    }

    pub fn lower(self, s: &str) -> String {
        match self {
            Ctype::Ascii => s.to_ascii_lowercase(),
            Ctype::Unicode => s.chars().map(simple_lower).collect(),
            Ctype::UnicodeFull => s.to_lowercase(),
        }
    }

    pub fn upper(self, s: &str) -> String {
        match self {
            Ctype::Ascii => s.to_ascii_uppercase(),
            Ctype::Unicode => s.chars().map(simple_upper).collect(),
            Ctype::UnicodeFull => s.to_uppercase(),
        }
    }

    /// Words are maximal runs of alphanumerics: the first character of each word is titlecased, the rest are
    /// lowercased, and everything else is copied unchanged.
    pub fn initcap(self, s: &str) -> String {
        // The characters around a capital sigma decide its lowercase, so that comes from the whole string.
        let lowered = if self == Ctype::UnicodeFull { s.to_lowercase() } else { String::new() };
        let mut lowered = lowered.chars();
        let mut out = String::with_capacity(s.len());
        let mut in_word = false;
        for c in s.chars() {
            let alnum = self.is_alnum(c);
            match self {
                Ctype::UnicodeFull => {
                    let lower = lowered.by_ref().take(c.to_lowercase().len());
                    if alnum && in_word {
                        out.extend(lower);
                    } else {
                        lower.for_each(drop);
                        if alnum { push_title(c, &mut out) } else { out.push(c) }
                    }
                }
                _ if !alnum => out.push(c),
                Ctype::Ascii => out.push(if in_word { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() }),
                // libc and the builtin C.UTF-8 capitalize with the uppercase mapping, also for digraphs.
                Ctype::Unicode => out.push(if in_word { simple_lower(c) } else { simple_upper(c) }),
            }
            in_word = alnum;
        }
        out
    }
}

/// The only character of a case mapping, or `c` when the mapping has several.
fn single(mut mapped: impl Iterator<Item = char>, c: char) -> char {
    match (mapped.next(), mapped.next()) {
        (Some(only), None) => only,
        _ => c,
    }
}

/// The full titlecase mapping of `c`.
pub(super) fn push_title(c: char, out: &mut String) {
    let upper: Vec<char> = c.to_uppercase().collect();
    let simple = simple_title(c);
    match upper.as_slice() {
        [_] => out.push(simple),
        _ if c == '\u{149}' => out.extend(upper),
        // Greek vowels with an iota subscript have titlecase letters of their own, or keep the subscript.
        [.., '\u{399}'] if ('\u{1f80}'..='\u{1ffc}').contains(&c) => match u32::from(c) {
            n @ 0x1f80..=0x1faf => out.extend(char::from_u32(n | 8)),
            n @ (0x1fb3 | 0x1fc3 | 0x1ff3) => out.extend(char::from_u32(n + 9)),
            0x1fbc | 0x1fcc | 0x1ffc => out.push(c),
            _ => out.extend(upper.iter().map(|&u| if u == '\u{399}' { '\u{345}' } else { u })),
        },
        [first, rest @ ..] => {
            out.push(*first);
            out.extend(rest.iter().flat_map(|u| u.to_lowercase()));
        }
        [] => out.push(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_follow_the_ctype() {
        assert_eq!(Ctype::Ascii.upper("\u{e9}\u{df}a"), "\u{e9}\u{df}A");
        assert_eq!(Ctype::Unicode.upper("\u{e9}\u{df}a"), "\u{c9}\u{df}A");
        assert_eq!(Ctype::UnicodeFull.upper("\u{e9}\u{df}a"), "\u{c9}SSA");
        assert_eq!(Ctype::UnicodeFull.lower("\u{391}\u{3a3}"), "\u{3b1}\u{3c2}");
        assert_eq!(Ctype::Ascii.initcap("\u{e9}a bc"), "\u{e9}A Bc");
        assert_eq!(Ctype::UnicodeFull.initcap("\u{149}a \u{1c6}b \u{df}X"), "\u{2bc}Na \u{1c5}b Ssx");
        assert_eq!(Ctype::UnicodeFull.initcap("\u{391}\u{3a3} \u{391}\u{3a3}\u{391}"), "\u{391}\u{3c2} \u{391}\u{3c3}\u{3b1}");
    }

    #[test]
    fn classes_follow_the_ctype() {
        let arabic_three = '\u{663}';
        assert!(Ctype::UnicodeFull.is_digit(arabic_three) && !Ctype::Unicode.is_digit(arabic_three));
        assert!(Ctype::Unicode.is_punct('$') && !Ctype::UnicodeFull.is_punct('$'));
        assert!(Ctype::Unicode.is_alpha('\u{e9}') && !Ctype::Ascii.is_alpha('\u{e9}'));
        assert!(Ctype::Ascii.is_space('\u{b}') && !Ctype::Ascii.is_space('\u{a0}'));
    }
}
