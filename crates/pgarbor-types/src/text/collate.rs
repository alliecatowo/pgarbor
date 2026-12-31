//! Comparison, sort keys and pattern matching under ICU collations. Strings are compared by ICU4X, whose
//! root data and tailorings are those of CLDR, like the ICU library PostgreSQL uses.
//!
//! Everything that compares, hashes or encodes text takes a [`TypeEnv`] and asks it for the
//! [`TextOrder`]. [`with_collation`] hands out an environment that answers with a collation, so arrays
//! and the functions that compare values by type follow it as well.
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use icu_properties::CodePointMapData;
use unicode_segmentation::UnicodeSegmentation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use unicode_normalization::char::canonical_combining_class;

use super::encoding::server_bytes;
use super::locale::push_title;
use crate::catalog_data::{BuiltinCast, Volatility};
use crate::context::{CompositeField, EnumLabel, RegKind, TypeEnv};
use crate::oids;
use crate::range::RangeInfo;
use crate::registry::TypeInfo;

/// How an environment orders text.
#[derive(Clone, Copy)]
pub enum TextOrder<'a> {
    /// By code point: the `builtin` and `libc` collations, whose locale is `C` or `C.UTF-8`.
    CodePoint,
    /// By the bytes of a database encoding, where that is not the order of the code points.
    Bytes(i32),
    Icu(&'a TextCollation),
    /// The inputs' implicit collations conflict: comparing two strings is an error.
    Indeterminate,
}

impl TextOrder<'_> {
    pub fn compare(self, a: &str, b: &str) -> Result<Ordering> {
        match self {
            TextOrder::CodePoint => Ok(a.as_bytes().cmp(b.as_bytes())),
            TextOrder::Bytes(encoding) => Ok(server_bytes(encoding, a).cmp(&server_bytes(encoding, b))),
            TextOrder::Icu(c) => Ok(c.compare(a, b)),
            TextOrder::Indeterminate => Err(indeterminate("comparison")),
        }
    }
}

/// 42P22 for a string operation whose collation cannot be determined.
pub(crate) fn indeterminate(operation: &str) -> PgError {
    let msg = format!("could not determine which collation to use for string {operation}");
    PgError::new(SqlState::INDETERMINATE_COLLATION, msg).with_hint("Use the COLLATE clause to set the collation explicitly.")
}

/// An ICU collation as `pg_collation` describes it.
pub struct TextCollation {
    icu: IcuCollator,
    pub deterministic: bool,
}

/// `colllocale`, `collicurules`, `collisdeterministic`.
type CollationKey = (String, Option<String>, bool);

thread_local! {
    /// Opened collations. Their settings are the key, so a changed definition never finds an old entry.
    static OPENED: RefCell<HashMap<CollationKey, Arc<TextCollation>>> = RefCell::new(HashMap::new());
}

/// Entries kept in [`OPENED`]: more only happens when collations are created in a loop.
const MAX_OPENED: usize = 64;

impl TextCollation {
    pub fn open(locale: &str, rules: Option<&str>, deterministic: bool) -> Result<Arc<TextCollation>> {
        let key = (locale.to_string(), rules.map(str::to_string), deterministic);
        if let Some(c) = OPENED.with(|o| o.borrow().get(&key).cloned()) {
            return Ok(c);
        }
        let opened = Arc::new(TextCollation { icu: IcuCollator::with_rules(locale, rules)?, deterministic });
        OPENED.with(|o| {
            let mut o = o.borrow_mut();
            if o.len() >= MAX_OPENED {
                o.clear();
            }
            o.insert(key, Arc::clone(&opened));
        });
        Ok(opened)
    }

    /// Strings a deterministic collation calls equal are ordered by their bytes.
    pub fn compare(&self, a: &str, b: &str) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        match self.icu.compare(a, b) {
            Ordering::Equal if self.deterministic => a.as_bytes().cmp(b.as_bytes()),
            order => order,
        }
    }

    /// `text LIKE pattern` for a nondeterministic collation.
    pub fn like(&self, text: &str, pattern: &str) -> Result<bool> {
        self.icu.like(text, pattern)
    }

    /// The first substring of `text` that equals the non-empty `needle`, as a byte range: the longest one that
    /// starts there (PG `text_position_next` for a nondeterministic collation). A match is never empty, even of a
    /// needle the collation ignores.
    pub fn find(&self, text: &str, needle: &str) -> Option<(usize, usize)> {
        if let Some(custom) = &self.icu.custom {
            return custom.find(text, needle);
        }
        let limit = self.icu.search_limit(needle);
        text.char_indices().map(|(start, _)| start).find_map(|start| {
            let rest = &text[start..];
            // Without this bound, every position compares every prefix of what follows.
            let reach = self.icu.reach(rest, limit);
            let shorter = rest[..reach].char_indices().rev().map(|(i, _)| i).filter(|&i| i > 0);
            let ends = std::iter::once(reach).chain(shorter);
            ends.map(|end| (start, start + end)).find(|&(start, end)| self.compare(&text[start..end], needle).is_eq())
        })
    }

    /// `text` split at every match of the non-empty `separator`.
    pub fn split<'t>(&self, mut text: &'t str, separator: &str) -> Vec<&'t str> {
        let mut parts = Vec::new();
        while let Some((start, end)) = self.find(text, separator) {
            parts.push(&text[..start]);
            text = &text[end..];
        }
        parts.push(text);
        parts
    }

    /// Whether `i` and `I` are different letters in the language of the collation.
    fn dotless_i(&self) -> bool {
        matches!(self.icu.language.as_str(), "tr" | "az")
    }

    /// Case mappings of these languages depend on neighboring characters in ways not implemented here.
    fn check_case_rules(&self, s: &str) -> Result<()> {
        if !s.is_ascii() && matches!(self.icu.language.as_str(), "el" | "hy" | "lt") {
            let what = format!("case mapping of non-ASCII text in the ICU language \"{}\"", self.icu.language);
            return Err(PgError::unimplemented("SQL-14", what));
        }
        Ok(())
    }

    /// `u_strToUpper`: the full mapping, which may give several characters for one.
    pub fn upper(&self, s: &str) -> Result<String> {
        self.check_case_rules(s)?;
        Ok(if self.dotless_i() { s.replace('i', "\u{130}").to_uppercase() } else { s.to_uppercase() })
    }

    /// `u_strToLower`: the full mapping, with the final form of sigma.
    pub fn lower(&self, s: &str) -> Result<String> {
        self.check_case_rules(s)?;
        Ok(if self.dotless_i() {
            turkic_i(s).to_lowercase()
        } else {
            s.to_lowercase()
        })
    }

    /// `u_strToTitle`: in every word of UAX #29, the first letter, number or symbol is titlecased and what
    /// follows it is lowercased.
    pub fn initcap(&self, s: &str) -> Result<String> {
        self.check_case_rules(s)?;
        // The root locale of CLDR, unlike UAX #29, breaks words at colons. The stand-ins have the same length.
        let words = s.replace(':', "!").replace('\u{fe55}', "\u{fe57}").replace('\u{ff1a}', "\u{ff01}");
        let mut out = String::with_capacity(s.len());
        let mut start = 0;
        for word in words.split_word_bounds() {
            let word_of_s = &s[start..start + word.len()];
            start += word.len();
            let Some((at, first)) = word_of_s.char_indices().find(|&(_, c)| takes_title(c)) else {
                out.push_str(word_of_s);
                continue;
            };
            out.push_str(&word_of_s[..at]);
            let from_first = &word_of_s[at..];
            let mut lowered_first = if self.dotless_i() { 1 } else { first.to_lowercase().count() };
            let dutch_ij = self.icu.language == "nl" && (from_first.starts_with("ij") || from_first.starts_with("IJ")
                || from_first.starts_with("iJ") || from_first.starts_with("Ij"));
            if dutch_ij {
                out.push_str("IJ");
                lowered_first += 1;
            } else if self.dotless_i() && first == 'i' {
                out.push('\u{130}');
            } else {
                push_title(first, &mut out);
            }
            out.extend(self.lower(from_first)?.chars().skip(lowered_first));
        }
        Ok(out)
    }

    /// `u_strFoldCase`: full case folding, given the simple one.
    pub fn fold(&self, s: &str, simple: fn(char) -> char) -> String {
        if self.dotless_i() && s.contains(['I', '\u{130}']) {
            return full_fold(&s.replace('I', "\u{131}").replace('\u{130}', "i"), simple);
        }
        full_fold(s, simple)
    }

    /// Bytes without a zero byte that order like the strings do under the ICU collator alone.
    pub fn sort_key(&self, s: &str) -> Vec<u8> {
        self.icu.sort_key(s)
    }
}

/// Whether ICU titlecasing of a word starts at `c`: a letter, number, symbol or private use character, but no
/// modifier letter without case.
fn takes_title(c: char) -> bool {
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    if category == GeneralCategory::ModifierLetter {
        return c.is_lowercase() || c.is_uppercase();
    }
    GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number).union(GeneralCategoryGroup::Symbol).contains(category)
        || category == GeneralCategory::PrivateUse
}

/// Full case folding, given the simple one.
pub(super) fn full_fold(s: &str, simple: fn(char) -> char) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{130}' => out.push_str("i\u{307}"),
            '\u{1e9e}' => out.push_str("ss"),
            // A character that folds to several is one whose uppercase has several.
            _ if c.to_uppercase().len() > 1 => out.extend(c.to_uppercase().flat_map(char::to_lowercase)),
            _ => out.push(simple(c)),
        }
    }
    out
}

/// The I's of `s` mapped to lower case the Turkic way (`SpecialCasing.txt`, `Before_Dot` and `After_I`): a dot
/// above that follows `I` makes it `i` and disappears, unless a starter or another mark above comes between them.
fn turkic_i(s: &str) -> String {
    let blocks = |c: char| matches!(canonical_combining_class(c), 0 | 230);
    let mut out = String::with_capacity(s.len());
    let mut after_i = false;
    for (at, c) in s.char_indices() {
        if after_i && c == '\u{307}' {
            after_i = false;
            continue;
        }
        after_i &= !blocks(c);
        match c {
            'I' => {
                after_i = s[at + 1..].chars().find(|&next| blocks(next)) == Some('\u{307}');
                out.push(if after_i { 'i' } else { '\u{131}' });
            }
            '\u{130}' => out.push('i'),
            _ => out.push(c),
        }
    }
    out
}

/// The text order of `env` when it is a nondeterministic collation.
pub(crate) fn nondeterministic(env: &dyn TypeEnv) -> Result<Option<&TextCollation>> {
    match env.text_order() {
        TextOrder::Icu(c) if !c.deterministic => Ok(Some(c)),
        TextOrder::Icu(_) | TextOrder::CodePoint | TextOrder::Bytes(_) => Ok(None),
        TextOrder::Indeterminate => Err(indeterminate("comparison")),
    }
}

/// The bytes a string hash reads: those of the string, or of its sort key under a nondeterministic
/// collation, so that equal strings hash alike.
pub(crate) fn hash_input<'s>(env: &dyn TypeEnv, s: &'s str) -> Result<std::borrow::Cow<'s, [u8]>> {
    match env.text_order() {
        TextOrder::Icu(c) if !c.deterministic => {
            let mut key: Vec<u8> = c.sort_key(s);
            key.push(0);
            Ok(key.into())
        }
        TextOrder::Indeterminate => Err(indeterminate("hashing")),
        _ => Ok(super::encoding::server_bytes(env.database_text().encoding, s)),
    }
}

/// 0A000 for what PostgreSQL does not do under a nondeterministic collation either.
pub(crate) fn refuse_nondeterministic(env: &dyn TypeEnv, operation: &str) -> Result<()> {
    match env.text_order() {
        TextOrder::Icu(c) if !c.deterministic => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("nondeterministic collations are not supported for {operation}"),
        )),
        _ => Ok(()),
    }
}

/// Run `f` in an environment that compares text under `collation`: `env` itself when that is code point
/// order (0 = no collation, or one in that order).
pub fn with_collation<R>(env: &dyn TypeEnv, collation: Oid, f: impl FnOnce(&dyn TypeEnv) -> Result<R>) -> Result<R> {
    match collation {
        0 => f(env),
        oids::DEFAULT_COLLATION if !env.database_text().icu => f(env),
        oids::INDETERMINATE_COLLATION => f(&CollatedEnv { env, collation: None }),
        _ => match env.open_collation(collation)? {
            None => f(env),
            Some(c) => f(&CollatedEnv { env, collation: Some(c) }),
        },
    }
}

/// `env` with another [`TypeEnv::text_order`]. Forwards every other method.
struct CollatedEnv<'a> {
    env: &'a dyn TypeEnv,
    /// `None`: indeterminate.
    collation: Option<Arc<TextCollation>>,
}

impl TypeEnv for CollatedEnv<'_> {
    fn typmod_like(&self, oid: Oid) -> Oid { self.env.typmod_like(oid) }
    fn text_order(&self) -> TextOrder<'_> {
        match &self.collation {
            Some(c) => TextOrder::Icu(c),
            None => TextOrder::Indeterminate,
        }
    }
    fn open_collation(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> { self.env.open_collation(oid) }
    fn database_text(&self) -> super::locale::DatabaseText { self.env.database_text() }
    fn collation_ctype(&self, oid: Oid) -> super::locale::Ctype { self.env.collation_ctype(oid) }
    fn collation_name(&self, oid: Oid) -> Option<String> { self.env.collation_name(oid) }
    fn record_shapes(&self) -> &crate::anon_record::RecordShapes { self.env.record_shapes() }
    fn type_info(&self, oid: Oid) -> Option<TypeInfo> { self.env.type_info(oid) }
    fn type_order(&self, oid: Oid) -> Option<crate::contrib::Order> { self.env.type_order(oid) }
    fn reg_as_oid(&self) -> bool { self.env.reg_as_oid() }
    fn reads_role_oids(&self) -> bool { self.env.reads_role_oids() }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> { self.env.type_by_name(schema, typname) }
    fn type_by_name_checked(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> { self.env.type_by_name_checked(schema, typname) }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> { self.env.enum_labels(oid) }
    fn enum_label_is_uncommitted(&self, enum_oid: Oid, label_oid: Oid) -> bool { self.env.enum_label_is_uncommitted(enum_oid, label_oid) }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> { self.env.composite_fields(type_oid) }
    fn row_version(&self, type_oid: Oid, attnum: usize) -> Option<crate::context::RowTypeVersion> { self.env.row_version(type_oid, attnum) }
    fn rowtype_inherits(&self, child: Oid, parent: Oid) -> bool { self.env.rowtype_inherits(child, parent) }
    fn range_info(&self, oid: Oid) -> Option<RangeInfo> { self.env.range_info(oid) }
    fn range_of_multirange(&self, oid: Oid) -> Option<Oid> { self.env.range_of_multirange(oid) }
    fn user_cast(&self, source: Oid, target: Oid) -> Option<BuiltinCast> { self.env.user_cast(source, target) }
    fn user_cast_function(&self, func: Oid) -> Option<(u8, Volatility)> { self.env.user_cast_function(func) }
    fn reg_lookup(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> { self.env.reg_lookup(kind, name) }
    fn reg_name(&self, kind: RegKind, oid: Oid) -> Option<String> { self.env.reg_name(kind, oid) }
    fn ts_config(&self, oid: Oid) -> Option<crate::tsearch::ConfigDef> { self.env.ts_config(oid) }
    fn ts_dictionary(&self, oid: Oid) -> Result<Option<Arc<crate::tslex::Dictionary>>> { self.env.ts_dictionary(oid) }
}

#[path = "collate_icu.rs"]
mod collate_icu;
pub use collate_icu::{check_settings, IcuCollator};

#[cfg(test)]
#[path = "collate_tests.rs"]
mod tests;
