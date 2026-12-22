//! Text search configurations and dictionaries, and the builtin ones.
use super::parser;
use pgarbor_common::Oid;
use std::collections::BTreeMap;

pub const DEFAULT_PARSER: Oid = 3722;
pub const SIMPLE_CONFIG: Oid = 3748;
pub const SIMPLE_DICT: Oid = 3765;
pub const SIMPLE_TEMPLATE: Oid = 3727;
pub const SNOWBALL_TEMPLATE: Oid = 13234;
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
}

/// A dictionary: its template and `name = value` options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictDef {
    pub template: Oid,
    pub options: Vec<(String, String)>,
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
    Some(ConfigDef { mappings })
}

/// The builtin dictionary with this OID.
pub fn builtin_dictionary(oid: Oid) -> Option<DictDef> {
    if oid == SIMPLE_DICT {
        return Some(DictDef { template: SIMPLE_TEMPLATE, options: Vec::new() });
    }
    let offset = oid.checked_sub(FIRST_SNOWBALL_DICT)?;
    let language = *LANGUAGES.get(offset as usize / 2).filter(|_| offset % 2 == 0)?;
    let mut options = vec![("language".to_string(), language.to_string())];
    if super::build::stopword_list(language).is_some() {
        options.push(("stopwords".to_string(), language.to_string()));
    }
    Some(DictDef { template: SNOWBALL_TEMPLATE, options })
}
