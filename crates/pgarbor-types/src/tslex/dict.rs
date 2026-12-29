//! Dictionary templates: option handling and single-token lexization (`dict_simple.c`,
//! `dict_snowball.c`, `dict_synonym.c`, `dict_ispell.c`, `dict_thesaurus.c`).

use std::collections::{BTreeMap, BTreeSet};

use pgarbor_common::{PgError, Result, SqlState};

use super::files;
use super::ispell::Ispell;
use super::contrib::{IntDict, Unaccent, Xsyn};
use super::thesaurus::Thesaurus;
use crate::text::locale::Ctype;

/// Longest token a Snowball stemmer is applied to, in bytes.
const MAX_STEMMED_BYTES: usize = 1000;

/// One lexeme produced by a dictionary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lexeme {
    pub text: String,
    /// Alternative readings of one token are numbered; 0 when there is only one.
    pub variant: u16,
    /// Match as a prefix in a query (`supernov:*`).
    pub prefix: bool,
    /// This lexeme starts at the position after the previous one.
    pub add_position: bool,
    /// A filtering dictionary's answer: the dictionaries after it see this text instead.
    pub filter: bool,
}

impl Lexeme {
    pub(super) fn new(text: impl Into<String>) -> Self {
        Lexeme { text: text.into(), variant: 0, prefix: false, add_position: false, filter: false }
    }
}

/// Value of a dictionary option. Numbers are stored unquoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionValue {
    Text(String),
    Number(String),
}

/// One `name [= value]` option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictOption {
    pub name: String,
    pub value: Option<OptionValue>,
}

impl DictOption {
    pub(super) fn string(&self) -> Result<&str> {
        match &self.value {
            Some(OptionValue::Text(s) | OptionValue::Number(s)) => Ok(s),
            None => Err(requires(&self.name, "parameter")),
        }
    }

    /// `defGetBoolean`.
    pub(super) fn boolean(&self) -> Result<bool> {
        match &self.value {
            None => Ok(true),
            Some(OptionValue::Number(n)) if n == "0" => Ok(false),
            Some(OptionValue::Number(n)) if n == "1" => Ok(true),
            Some(OptionValue::Text(s)) if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("on") => Ok(true),
            Some(OptionValue::Text(s)) if s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off") => Ok(false),
            _ => Err(requires(&self.name, "Boolean value")),
        }
    }
}

fn requires(name: &str, what: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a {what}"))
}

pub(super) fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

pub(super) fn once<T>(slot: &mut Option<T>, label: &str, value: impl FnOnce() -> Result<T>) -> Result<()> {
    if slot.is_some() {
        return Err(invalid(format!("multiple {label} parameters")));
    }
    *slot = Some(value()?);
    Ok(())
}

/// The `dictinitoption` text of `pg_ts_dict`. `quote` is `quote_identifier`.
pub fn serialize_options(options: &[DictOption], quote: impl Fn(&str) -> Result<String>) -> Result<Option<String>> {
    let mut out = Vec::with_capacity(options.len());
    for option in options {
        let value = match &option.value {
            Some(OptionValue::Number(n)) => n.clone(),
            _ => {
                let s = option.string()?;
                let escape = if s.contains('\\') { "E" } else { "" };
                format!("{escape}'{}'", s.replace('\'', "''").replace('\\', "\\\\"))
            }
        };
        out.push(format!("{} = {value}", quote(&option.name)?));
    }
    Ok((!out.is_empty()).then(|| out.join(", ")))
}

/// Inverse of [`serialize_options`].
pub fn deserialize_options(text: &str) -> Result<Vec<DictOption>> {
    let corrupt = || PgError::internal(format!("invalid dictionary option list: \"{text}\""));
    let mut rest = text.trim_start();
    let mut out = Vec::new();
    // Read a quoted run, where a doubled quote stands for itself.
    fn quoted(rest: &mut &str, quote: char, backslashes: bool) -> Option<String> {
        let mut out = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == quote || (backslashes && c == '\\') {
                if chars.peek().is_some_and(|&(_, next)| next == c) {
                    out.push(c);
                    chars.next();
                    continue;
                }
                if c == quote {
                    *rest = &rest[i + c.len_utf8()..];
                    return Some(out);
                }
            }
            out.push(c);
        }
        None
    }
    while !rest.is_empty() {
        let name = if let Some(after) = rest.strip_prefix('"') {
            rest = after;
            quoted(&mut rest, '"', false).ok_or_else(corrupt)?
        } else {
            let end = rest.find(|c: char| c == '=' || c.is_whitespace()).ok_or_else(corrupt)?;
            let name = rest[..end].to_owned();
            rest = &rest[end..];
            name
        };
        rest = rest.trim_start().strip_prefix('=').ok_or_else(corrupt)?.trim_start();
        let value = if let Some(after) = rest.strip_prefix("E'") {
            rest = after;
            OptionValue::Text(quoted(&mut rest, '\'', true).ok_or_else(corrupt)?)
        } else if let Some(after) = rest.strip_prefix('\'') {
            rest = after;
            OptionValue::Text(quoted(&mut rest, '\'', false).ok_or_else(corrupt)?)
        } else {
            let end = rest.find(|c: char| c == ',' || c.is_whitespace()).unwrap_or(rest.len());
            let value = rest[..end].to_owned();
            rest = &rest[end..];
            OptionValue::Number(value)
        };
        out.push(DictOption { name, value: Some(value) });
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
    }
    Ok(out)
}

/// The builtin dictionary templates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    Simple,
    Synonym,
    Ispell,
    Thesaurus,
    Snowball,
    Unaccent,
    Intdict,
    Xsyn,
}

impl Template {
    /// The template an extension's `lexize` function implements.
    pub fn of_extension_symbol(symbol: &str) -> Option<Template> {
        match symbol {
            "unaccent_lexize" => Some(Template::Unaccent),
            "dintdict_lexize" => Some(Template::Intdict),
            "dxsyn_lexize" => Some(Template::Xsyn),
            _ => None,
        }
    }

    /// The name of the `init` function that goes with it.
    pub fn extension_init(self) -> Option<&'static str> {
        match self {
            Template::Unaccent => Some("unaccent_init"),
            Template::Intdict => Some("dintdict_init"),
            Template::Xsyn => Some("dxsyn_init"),
            _ => None,
        }
    }
}

/// Lower case as the builtin `C.UTF-8` locale maps it (one character to one character).
pub(super) fn lower(text: &str) -> String {
    text.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

/// Whether PostgreSQL ships a stop word file of this name.
pub fn has_stop_words(name: &str) -> bool {
    files::read(name, "stop", "stop-word").is_ok()
}

fn stop_words(name: &str) -> Result<BTreeSet<String>> {
    let text = files::read(name, "stop", "stop-word")?;
    Ok(text.lines().filter_map(|line| line.split_whitespace().next()).map(lower).collect())
}

/// The stemming algorithm of a `language`. PostgreSQL 18 carries Snowball of the 2.2 era.
/// `rust-stemmers` reproduces it exactly for the languages Snowball has revised since; `frostem`
/// (current Snowball) covers the rest, with [`stem`] undoing its revisions.
#[derive(Clone, Copy)]
pub enum Algorithm {
    Old(rust_stemmers::Algorithm),
    #[cfg(feature = "full-stemmers")]
    New(frostem::Algorithm),
}

impl std::fmt::Debug for Algorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Algorithm")
    }
}

fn algorithm(language: &str) -> Option<Algorithm> {
    #[cfg(feature = "full-stemmers")]
    use frostem::Algorithm as N;
    use rust_stemmers::Algorithm as O;
    #[cfg(feature = "full-stemmers")]
    use Algorithm::New;
    use Algorithm::Old;
    const LANGUAGES: &[(&str, Algorithm)] = &[
        ("arabic", Old(O::Arabic)),
        #[cfg(feature = "full-stemmers")]
        ("armenian", New(N::Armenian)),
        #[cfg(feature = "full-stemmers")]
        ("basque", New(N::Basque)),
        #[cfg(feature = "full-stemmers")]
        ("catalan", New(N::Catalan)),
        ("danish", Old(O::Danish)),
        // PostgreSQL 18's "dutch" is the Porter-style stemmer upstream has since renamed.
        #[cfg(feature = "full-stemmers")]
        ("dutch", New(N::DutchPorter)),
        ("english", Old(O::English)),
        #[cfg(feature = "full-stemmers")]
        ("estonian", New(N::Estonian)),
        ("finnish", Old(O::Finnish)),
        #[cfg(feature = "full-stemmers")]
        ("french", New(N::French)),
        #[cfg(feature = "full-stemmers")]
        ("german", New(N::German)),
        ("greek", Old(O::Greek)),
        #[cfg(feature = "full-stemmers")]
        ("hindi", New(N::Hindi)),
        #[cfg(feature = "full-stemmers")]
        ("hungarian", New(N::Hungarian)),
        #[cfg(feature = "full-stemmers")]
        ("indonesian", New(N::Indonesian)),
        #[cfg(feature = "full-stemmers")]
        ("irish", New(N::Irish)),
        #[cfg(feature = "full-stemmers")]
        ("italian", New(N::Italian)),
        #[cfg(feature = "full-stemmers")]
        ("lithuanian", New(N::Lithuanian)),
        #[cfg(feature = "full-stemmers")]
        ("nepali", New(N::Nepali)),
        ("norwegian", Old(O::Norwegian)),
        #[cfg(feature = "full-stemmers")]
        ("porter", New(N::Porter)),
        #[cfg(not(feature = "full-stemmers"))]
        ("porter", Old(O::English)),
        #[cfg(feature = "full-stemmers")]
        ("portuguese", New(N::Portuguese)),
        #[cfg(feature = "full-stemmers")]
        ("romanian", New(N::Romanian)),
        #[cfg(feature = "full-stemmers")]
        ("russian", New(N::Russian)),
        #[cfg(feature = "full-stemmers")]
        ("serbian", New(N::Serbian)),
        #[cfg(feature = "full-stemmers")]
        ("spanish", New(N::Spanish)),
        ("swedish", Old(O::Swedish)),
        ("tamil", Old(O::Tamil)),
        #[cfg(feature = "full-stemmers")]
        ("turkish", New(N::Turkish)),
        #[cfg(feature = "full-stemmers")]
        ("yiddish", New(N::Yiddish)),
    ];
    LANGUAGES.iter().find(|(name, _)| name.eq_ignore_ascii_case(language)).map(|(_, a)| *a)
}

/// Snowball 2.2, which PostgreSQL ships, keeps the double consonant of short stems such as
/// "added" and "egging"; the Rust port predates that rule.
fn keep_short_double(word: &str, stem: &mut String) {
    if let [first @ (b'a' | b'e' | b'o'), second] = stem.as_bytes() {
        let (first, second) = (*first, *second);
        if b"bdfgmnprt".contains(&second)
            && word.as_bytes().starts_with(&[first, second, second])
            && ["ed", "ing", "edly", "ingly"].iter().any(|s| word.get(3..) == Some(*s))
        {
            stem.push(char::from(second));
        }
    }
}

/// Stem a lower-cased word. An empty stem leaves the word as it was.
fn stem(algorithm: Algorithm, word: &str) -> String {
    let stemmed = match algorithm {
        Algorithm::Old(old) => {
            let mut stem = rust_stemmers::Stemmer::create(old).stem(word).into_owned();
            if matches!(old, rust_stemmers::Algorithm::English) {
                keep_short_double(word, &mut stem);
            }
            stem
        }
        #[cfg(feature = "full-stemmers")]
        Algorithm::New(new) => {
            let stemmer = frostem::Stemmer::new(new);
            match new {
                // Newer German removes an "et" ending. A trailing "q" matches no suffix, so
                // stemming with it applies only the spelling normalization.
                frostem::Algorithm::German if word.ends_with("et") => {
                    let mut out = stemmer.stem(&format!("{word}q")).into_owned();
                    out.pop();
                    out
                }
                // PostgreSQL drops an apostrophe and what follows before stemming, and leaves
                // a word that starts with one alone.
                frostem::Algorithm::Turkish if word.contains('\'') => match word.split_once('\'') {
                    Some((head, _)) if !head.is_empty() => stemmer.stem(head).into_owned(),
                    _ => String::new(),
                },
                _ => stemmer.stem(word).into_owned(),
            }
        }
    };
    if stemmed.is_empty() {
        word.to_owned()
    } else {
        stemmed
    }
}

/// An initialized dictionary.
#[derive(Debug)]
pub enum Dictionary {
    Simple { stop: BTreeSet<String>, accept: bool },
    Snowball { algorithm: Algorithm, stop: BTreeSet<String> },
    Synonym { words: BTreeMap<String, (String, bool)>, case_sensitive: bool },
    Ispell { ispell: Box<Ispell>, stop: BTreeSet<String> },
    Thesaurus(Box<Thesaurus>),
    Unaccent(Box<Unaccent>),
    Intdict(IntDict),
    Xsyn(Box<Xsyn>),
}

impl Dictionary {
    /// The template's init function. `subdictionary` resolves the `Dictionary` option of a
    /// thesaurus. `ctype` is that of the database, with which a thesaurus reads its rules.
    pub fn build(
        ctype: Ctype,
        template: Template,
        options: &[DictOption],
        subdictionary: &dyn Fn(&str) -> Result<Dictionary>,
    ) -> Result<Dictionary> {
        match template {
            Template::Unaccent => Ok(Dictionary::Unaccent(Box::new(Unaccent::build(options)?))),
            Template::Intdict => Ok(Dictionary::Intdict(IntDict::build(options)?)),
            Template::Xsyn => Ok(Dictionary::Xsyn(Box::new(Xsyn::build(options)?))),
            Template::Simple => {
                let (mut stop, mut accept) = (None, None);
                for option in options {
                    match option.name.as_str() {
                        "stopwords" => once(&mut stop, "StopWords", || stop_words(option.string()?))?,
                        "accept" => once(&mut accept, "Accept", || option.boolean())?,
                        other => return Err(invalid(format!("unrecognized simple dictionary parameter: \"{other}\""))),
                    }
                }
                Ok(Dictionary::Simple { stop: stop.unwrap_or_default(), accept: accept.unwrap_or(true) })
            }
            Template::Snowball => {
                let (mut stop, mut language) = (None, None);
                for option in options {
                    match option.name.as_str() {
                        "stopwords" => once(&mut stop, "StopWords", || stop_words(option.string()?))?,
                        "language" => once(&mut language, "Language", || {
                            let name = option.string()?;
                            algorithm(name).ok_or_else(|| {
                                PgError::new(
                                    SqlState::UNDEFINED_OBJECT,
                                    format!("no Snowball stemmer available for language \"{name}\" and encoding \"UTF8\""),
                                )
                            })
                        })?,
                        other => return Err(invalid(format!("unrecognized Snowball parameter: \"{other}\""))),
                    }
                }
                let algorithm = language.ok_or_else(|| invalid("missing Language parameter"))?;
                Ok(Dictionary::Snowball { algorithm, stop: stop.unwrap_or_default() })
            }
            Template::Synonym => {
                let (mut file, mut case_sensitive) = (None, false);
                for option in options {
                    match option.name.as_str() {
                        "synonyms" => file = Some(option.string()?),
                        "casesensitive" => case_sensitive = option.boolean()?,
                        other => return Err(invalid(format!("unrecognized synonym parameter: \"{other}\""))),
                    }
                }
                let file = file.ok_or_else(|| invalid("missing Synonyms parameter"))?;
                let mut words = BTreeMap::new();
                for line in files::read(file, "syn", "synonym")?.lines() {
                    let mut fields = line.split_whitespace();
                    let (Some(word), Some(replacement)) = (fields.next(), fields.next()) else {
                        continue;
                    };
                    let (replacement, prefix) = match replacement.strip_suffix('*') {
                        Some(stem) => (stem, true),
                        None => (replacement, false),
                    };
                    let fold = |s: &str| if case_sensitive { s.to_owned() } else { lower(s) };
                    words.insert(fold(word), (fold(replacement), prefix));
                }
                Ok(Dictionary::Synonym { words, case_sensitive })
            }
            Template::Ispell => {
                let (mut dict, mut affix, mut stop) = (None, None, None);
                for option in options {
                    match option.name.as_str() {
                        "dictfile" => once(&mut dict, "DictFile", || {
                            files::read(option.string()?, "dict", "dictionary")
                        })?,
                        "afffile" => once(&mut affix, "AffFile", || {
                            files::read(option.string()?, "affix", "affix")
                        })?,
                        "stopwords" => once(&mut stop, "StopWords", || stop_words(option.string()?))?,
                        other => return Err(invalid(format!("unrecognized Ispell parameter: \"{other}\""))),
                    }
                }
                let affix = affix.ok_or_else(|| invalid("missing AffFile parameter"))?;
                let dict = dict.ok_or_else(|| invalid("missing DictFile parameter"))?;
                Ok(Dictionary::Ispell {
                    ispell: Box::new(Ispell::load(dict, affix)?),
                    stop: stop.unwrap_or_default(),
                })
            }
            Template::Thesaurus => {
                let (mut file, mut sub) = (None, None);
                for option in options {
                    match option.name.as_str() {
                        "dictfile" => once(&mut file, "DictFile", || {
                            files::read(option.string()?, "ths", "thesaurus")
                        })?,
                        "dictionary" => once(&mut sub, "Dictionary", || option.string())?,
                        other => return Err(invalid(format!("unrecognized Thesaurus parameter: \"{other}\""))),
                    }
                }
                let file = file.ok_or_else(|| invalid("missing DictFile parameter"))?;
                let sub = sub.ok_or_else(|| invalid("missing Dictionary parameter"))?;
                Ok(Dictionary::Thesaurus(Box::new(Thesaurus::load(ctype, file, subdictionary(sub)?)?)))
            }
        }
    }

    /// What `ts_lexize` reports for one token: `None` when the token is not recognized, an empty
    /// list for a stop word. `ctype` is that of the default collation.
    pub fn lexize(&self, ctype: Ctype, token: &str) -> Option<Vec<Lexeme>> {
        match self {
            Dictionary::Simple { stop, accept } => {
                let word = ctype.lower(token);
                if word.is_empty() || stop.contains(&word) {
                    Some(Vec::new())
                } else {
                    accept.then(|| vec![Lexeme::new(word)])
                }
            }
            Dictionary::Snowball { algorithm, stop } => {
                let word = ctype.lower(token);
                if token.len() > MAX_STEMMED_BYTES {
                    Some(vec![Lexeme::new(word)])
                } else if word.is_empty() || stop.contains(&word) {
                    Some(Vec::new())
                } else {
                    Some(vec![Lexeme::new(stem(*algorithm, &word))])
                }
            }
            Dictionary::Synonym { words, case_sensitive } => {
                let found = if *case_sensitive { words.get(token) } else { words.get(&ctype.lower(token)) };
                found.map(|(text, prefix)| vec![Lexeme { prefix: *prefix, ..Lexeme::new(text.clone()) }])
            }
            Dictionary::Ispell { ispell, stop } => {
                if token.is_empty() {
                    return None;
                }
                let mut found = ispell.normalize(&ctype.lower(token));
                if found.is_empty() {
                    return None;
                }
                found.retain(|lexeme| !stop.contains(&lexeme.text));
                Some(found)
            }
            Dictionary::Thesaurus(thesaurus) => thesaurus.lexize(ctype, token),
            Dictionary::Unaccent(rules) => {
                rules.replace(token).map(|text| vec![Lexeme { filter: true, ..Lexeme::new(text) }])
            }
            Dictionary::Intdict(dict) => dict.lexize(token),
            Dictionary::Xsyn(dict) => dict.lexize(token),
        }
    }
}
