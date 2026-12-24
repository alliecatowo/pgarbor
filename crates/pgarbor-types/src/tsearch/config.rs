//! Text search configurations and dictionaries, and the builtin ones.
use super::parser;
use crate::tslex::{DictOption, Dictionary, OptionValue, Template};
use pgarbor_common::{Oid, PgError, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const DEFAULT_PARSER: Oid = 3722;
pub const SIMPLE_CONFIG: Oid = 3748;
pub const SIMPLE_DICT: Oid = 3765;
const FIRST_SNOWBALL_DICT: Oid = 13235;
const ENGLISH_DICT: Oid = 13247;

/// The snowball languages in PostgreSQL's initialization order, which fixes their OIDs: each has
/// a `<name>_stem` dictionary followed by a `<name>` configuration.
pub const LANGUAGES: [&str; 29] = [
    "arabic", "armenian", "basque", "catalan", "danish", "dutch", "english", "estonian", "finnish", "french",
    "german", "greek", "hindi", "hungarian", "indonesian", "irish", "italian", "lithuanian", "nepali",
    "norwegian", "portuguese", "romanian", "russian", "serbian", "spanish", "swedish", "tamil", "turkish",
    "yiddish",
];

/// A configuration: the dictionaries tried, in order, for each parser token type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDef {
    pub mappings: BTreeMap<i32, Vec<Oid>>,
    /// Whether the configuration's parser has a headline method.
    pub headline: bool,
}

/// The builtin configuration with this OID.
pub fn builtin_config(oid: Oid) -> Option<ConfigDef> {
    let (ascii, other) = if oid == SIMPLE_CONFIG {
        (SIMPLE_DICT, SIMPLE_DICT)
    } else {
        let offset = oid.checked_sub(FIRST_SNOWBALL_DICT + 1)?;
        let language = *LANGUAGES.get(offset as usize / 2).filter(|_| offset % 2 == 0)?;
        let own = oid - 1;
        (if matches!(language, "hindi" | "russian") { ENGLISH_DICT } else { own }, own)
    };
    let mappings = (1..=23)
        .filter(|t| {
            !matches!(
                *t as u8,
                parser::BLANK | parser::TAG | parser::PROTOCOL | parser::ENTITY
            )
        })
        .map(|token| {
            let dict = match token as u8 {
                parser::ASCIIWORD | parser::HWORD_ASCIIPART | parser::ASCIIHWORD => ascii,
                parser::WORD | parser::HWORD_PART | parser::HWORD => other,
                _ => SIMPLE_DICT,
            };
            (token, vec![dict])
        })
        .collect();
    Some(ConfigDef { mappings, headline: true })
}

/// The builtin dictionary with this OID, initialized.
pub fn builtin_dictionary(oid: Oid) -> Result<Option<Arc<Dictionary>>> {
    let text = |name: &str, value: &str| DictOption {
        name: name.to_string(),
        value: Some(OptionValue::Text(value.to_string())),
    };
    let (template, options) = if oid == SIMPLE_DICT {
        (Template::Simple, Vec::new())
    } else {
        let Some(offset) = oid.checked_sub(FIRST_SNOWBALL_DICT) else { return Ok(None) };
        let Some(&language) = LANGUAGES.get(offset as usize / 2).filter(|_| offset % 2 == 0) else {
            return Ok(None);
        };
        let mut options = vec![text("language", language)];
        if crate::tslex::has_stop_words(language) {
            options.push(text("stopwords", language));
        }
        (Template::Snowball, options)
    };
    let dictionary =
        Dictionary::build(Default::default(), template, &options, &|_| Err(PgError::internal("unexpected subdictionary")))?;
    Ok(Some(Arc::new(dictionary)))
}
