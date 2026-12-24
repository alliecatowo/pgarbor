//! Comparison, sort keys and pattern matching under ICU collations. Strings are compared by ICU4X, whose
//! root data and tailorings are those of CLDR, like the ICU library PostgreSQL uses.
//!
//! Everything that compares, hashes or encodes text takes a [`TypeEnv`] and asks it for the
//! [`TextOrder`]. [`with_collation`] hands out an environment that answers with a collation, so arrays
//! and the functions that compare values by type follow it as well.
use super::icu_rules::{self, RuleCheck};
use super::tailoring::{PlainKeys, Tailoring};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, MaxVariable, Strength};
use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use icu_properties::CodePointMapData;
use unicode_segmentation::UnicodeSegmentation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use unicode_normalization::char::canonical_combining_class;

use super::encoding::server_bytes;
use super::like::escape_end_error;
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
    fn typmod_like(&self, oid: Oid) -> Oid {
        self.env.typmod_like(oid)
    }
    fn text_order(&self) -> TextOrder<'_> {
        match &self.collation {
            Some(c) => TextOrder::Icu(c),
            None => TextOrder::Indeterminate,
        }
    }
    fn open_collation(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> {
        self.env.open_collation(oid)
    }
    fn database_text(&self) -> super::locale::DatabaseText {
        self.env.database_text()
    }
    fn collation_ctype(&self, oid: Oid) -> super::locale::Ctype {
        self.env.collation_ctype(oid)
    }
    fn collation_name(&self, oid: Oid) -> Option<String> {
        self.env.collation_name(oid)
    }
    fn record_shapes(&self) -> &crate::anon_record::RecordShapes {
        self.env.record_shapes()
    }
    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        self.env.type_info(oid)
    }
    fn type_order(&self, oid: Oid) -> Option<crate::contrib::Order> {
        self.env.type_order(oid)
    }
    fn reg_as_oid(&self) -> bool {
        self.env.reg_as_oid()
    }
    fn reads_role_oids(&self) -> bool {
        self.env.reads_role_oids()
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        self.env.type_by_name(schema, typname)
    }
    fn type_by_name_checked(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        self.env.type_by_name_checked(schema, typname)
    }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> {
        self.env.enum_labels(oid)
    }
    fn enum_label_is_uncommitted(&self, enum_oid: Oid, label_oid: Oid) -> bool {
        self.env.enum_label_is_uncommitted(enum_oid, label_oid)
    }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        self.env.composite_fields(type_oid)
    }
    fn row_version(&self, type_oid: Oid, attnum: usize) -> Option<crate::context::RowTypeVersion> {
        self.env.row_version(type_oid, attnum)
    }
    fn rowtype_inherits(&self, child: Oid, parent: Oid) -> bool {
        self.env.rowtype_inherits(child, parent)
    }
    fn range_info(&self, oid: Oid) -> Option<RangeInfo> {
        self.env.range_info(oid)
    }
    fn range_of_multirange(&self, oid: Oid) -> Option<Oid> {
        self.env.range_of_multirange(oid)
    }
    fn user_cast(&self, source: Oid, target: Oid) -> Option<BuiltinCast> {
        self.env.user_cast(source, target)
    }
    fn user_cast_function(&self, func: Oid) -> Option<(u8, Volatility)> {
        self.env.user_cast_function(func)
    }
    fn reg_lookup(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        self.env.reg_lookup(kind, name)
    }
    fn reg_name(&self, kind: RegKind, oid: Oid) -> Option<String> {
        self.env.reg_name(kind, oid)
    }
    fn ts_config(&self, oid: Oid) -> Option<crate::tsearch::ConfigDef> {
        self.env.ts_config(oid)
    }
    fn ts_dictionary(&self, oid: Oid) -> Result<Option<Arc<crate::tslex::Dictionary>>> {
        self.env.ts_dictionary(oid)
    }
}

/// An open ICU collation.
pub struct IcuCollator {
    collator: CollatorBorrowed<'static>,
    /// The same collator at primary strength.
    primary: CollatorBorrowed<'static>,
    language: String,
    custom: Option<Custom>,
}

/// Custom rules and what they are applied with.
struct Custom {
    tailoring: Tailoring,
    keys: Keys,
}

impl Custom {
    /// [`TextCollation::find`] under custom rules, which can give a long string fewer weights than its
    /// prefixes: the tertiary level says which prefixes are worth a sort key.
    fn find(&self, text: &str, needle: &str) -> Option<(usize, usize)> {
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
    fn with_rules(tag: &str, rules: Option<&str>) -> Result<IcuCollator> {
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
    fn search_limit(&self, needle: &str) -> usize {
        // A contraction of the locale can weigh less than the characters it starts with, by a few bytes.
        const CONTRACTION: usize = 8;
        self.primary_weights(needle).len() + CONTRACTION
    }

    /// The length of a prefix of `text` that outweighs `limit`, at most about a quarter longer than the
    /// shortest one, or of all of `text`. A longer prefix has at least its weights, so no match ends after it.
    fn reach(&self, text: &str, limit: usize) -> usize {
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

    fn sort_key(&self, s: &str) -> Vec<u8> {
        match &self.custom {
            Some(c) => c.tailoring.sort_key(s, &c.keys),
            None => collator_key(&self.collator, s),
        }
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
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

#[cfg(test)]
mod tests {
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
}
