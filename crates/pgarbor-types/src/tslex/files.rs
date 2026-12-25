//! The `tsearch_data` files PostgreSQL 18.6 ships. A container has no share directory, so these
//! are the only dictionary files that exist.
//!
//! `english.dict` and `english.affix` are not PostgreSQL's: they are `en_US.dic` and `en_US.aff`,
//! unchanged, of the Debian package hunspell-en-us 2020.12.07-4 (SCOWL), distributed under the
//! notice in `data/english.copyright`. The test oracle mounts the same two files.

use pgarbor_common::{PgError, Result, SqlState};

/// Where the reference server keeps them; only used in messages.
const SHARE: &str = "/usr/share/postgresql/18/tsearch_data";

macro_rules! files {
    ($($name:literal),+ $(,)?) => {
        const FILES: &[(&str, &str)] = &[$(($name, include_str!(concat!("data/", $name)))),+];
    };
}

files![
    "danish.stop",
    "dutch.stop",
    "english.stop",
    "finnish.stop",
    "french.stop",
    "german.stop",
    "hungarian.stop",
    "italian.stop",
    "nepali.stop",
    "norwegian.stop",
    "portuguese.stop",
    "russian.stop",
    "spanish.stop",
    "swedish.stop",
    "turkish.stop",
    "synonym_sample.syn",
    "thesaurus_sample.ths",
    "ispell_sample.dict",
    "ispell_sample.affix",
    "hunspell_sample.affix",
    "hunspell_sample_long.affix",
    "hunspell_sample_long.dict",
    "hunspell_sample_num.affix",
    "hunspell_sample_num.dict",
    "english.dict",
    "english.affix",
    // Of the unaccent and dict_xsyn extensions.
    "unaccent.rules",
    "xsyn_sample.rules",
];

/// The contents of `<base>.<extension>`, as `get_tsearch_config_filename` finds it.
pub(super) fn read(base: &str, extension: &str, kind: &str) -> Result<&'static str> {
    if !base.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid text search configuration file name \"{base}\""),
        ));
    }
    let name = format!("{base}.{extension}");
    FILES.iter().find(|(file, _)| *file == name).map(|(_, text)| *text).ok_or_else(|| {
        PgError::new(
            SqlState::from_code("F0000").unwrap_or(SqlState::INTERNAL_ERROR),
            format!("could not open {kind} file \"{SHARE}/{name}\": No such file or directory"),
        )
    })
}
