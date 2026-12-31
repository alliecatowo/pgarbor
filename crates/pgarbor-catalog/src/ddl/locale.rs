//! Locale names of the three collation providers, as CREATE COLLATION and CREATE DATABASE check and
//! spell them. The libc locales are those of the reference container (glibc 2.41 with `C`, `POSIX`,
//! `C.UTF-8` and `en_US.UTF-8`).
use crate::txn::CatalogTxn;
use crate::builtin;
use pgarbor_common::{PgError, Result, Severity, SqlState};

/// The locale the server runs under, which an empty libc locale name stands for.
const SERVER_LOCALE: &str = "C.UTF-8";

/// `setlocale(name)`: the name the locale goes by, `None` when there is no such locale.
pub(super) fn libc_locale(name: &str) -> Option<&str> {
    match name {
        "" => return Some(SERVER_LOCALE),
        "C" | "POSIX" => return Some("C"),
        _ => {}
    }
    let (language, codeset) = name.split_once('.')?;
    let utf8 = matches!(codeset.to_ascii_lowercase().as_str(), "utf8" | "utf-8");
    (utf8 && matches!(language, "C" | "en_US")).then_some(name)
}

/// PG `pg_get_encoding_from_locale` for a name [`libc_locale`] knows: `None` when it suits every encoding.
fn libc_encoding(name: &str) -> Option<i32> {
    (name != "C" && name != "POSIX").then_some(builtin::UTF8_ENCODING)
}

/// glibc's version of a locale (`None` for the C locales).
fn libc_version(name: &str) -> Option<String> {
    let n = name.to_ascii_lowercase();
    (n != "c" && n != "posix" && !n.starts_with("c.")).then(|| "2.41".to_string())
}

/// PG `builtin_validate_locale`: the canonical name, for a database or collation in `encoding`.
pub(super) fn builtin_locale(encoding: i32, name: &str) -> Result<&'static str> {
    let canonical = match name {
        "C" => return Ok("C"),
        "C.UTF-8" | "C.UTF8" => "C.UTF-8",
        "PG_UNICODE_FAST" => "PG_UNICODE_FAST",
        _ => {
            let e = format!("invalid locale name \"{name}\" for builtin provider");
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, e));
        }
    };
    if encoding != builtin::UTF8_ENCODING {
        let encoding = crate::ext::encoding_name(encoding);
        let e = format!("encoding \"{encoding}\" does not match locale \"{canonical}\"");
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, e));
    }
    Ok(canonical)
}

/// PG `check_encoding_locale_matches`. A superuser may put any bytes in a SQL_ASCII database.
pub(super) fn check_libc_encoding(encoding: i32, collate: &str, ctype: &str, superuser: bool) -> Result<()> {
    for (parameter, locale) in [("LC_CTYPE", ctype), ("LC_COLLATE", collate)] {
        match libc_encoding(locale) {
            Some(needed) if needed != encoding && !(encoding == pgarbor_types::text::encoding::SQL_ASCII && superuser) => {
                let (encoding, needed) = (crate::ext::encoding_name(encoding), crate::ext::encoding_name(needed));
                let e = format!("encoding \"{encoding}\" does not match locale \"{locale}\"");
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e)
                    .with_detail(format!("The chosen {parameter} setting requires encoding \"{needed}\".")));
            }
            _ => {}
        }
    }
    Ok(())
}

/// PG `is_encoding_supported_by_icu`.
pub(crate) fn icu_supports_encoding(encoding: i32) -> bool {
    // All but SQL_ASCII, EUC_JIS_2004, MULE_INTERNAL, LATIN10 and WIN874.
    !matches!(encoding, 0 | 5 | 7 | 17 | 21) && (0..=34).contains(&encoding)
}

/// `get_collation_actual_version`: the version a collation with these names has now. CREATE
/// COLLATION records it and `pg_collation_actual_version` reports it for user collations.
pub fn actual_collation_version(provider: u8, collate: Option<&str>, locale: Option<&str>) -> Option<String> {
    match provider {
        b'c' => collate.and_then(libc_version),
        b'b' => locale.map(|_| "1".to_string()),
        _ => locale.map(icu_version),
    }
}

/// ICU collator version of a locale tag: the version PG's own ICU collations carry for that locale
/// (or its language), else the root version.
fn icu_version(tag: &str) -> String {
    let base = if tag == "en-US-u-va-posix" { tag } else { tag.split("-u-").next().unwrap_or(tag) };
    let known = |locale: &str| {
        let of = |c: &&builtin::BuiltinCollation| c.provider == b'i' && c.locale == Some(locale);
        builtin::COLLATIONS.iter().find(of).and_then(|c| c.version)
    };
    let language = base.split('-').next().unwrap_or(base);
    known(base).or_else(|| known(language)).or_else(|| known("und")).unwrap_or("153.128").to_string()
}

/// ICU's keyword names and values that BCP 47 spells differently.
const KEYWORDS: &[(&str, &str)] = &[
    ("calendar", "ca"),
    ("colalternate", "ka"),
    ("colbackwards", "kb"),
    ("colcasefirst", "kf"),
    ("colcaselevel", "kc"),
    ("colhiraganaquaternary", "kh"),
    ("collation", "co"),
    ("colnormalization", "kk"),
    ("colnumeric", "kn"),
    ("colreorder", "kr"),
    ("colstrength", "ks"),
    ("currency", "cu"),
    ("numbers", "nu"),
];
const KEYWORD_VALUES: &[(&str, &str)] = &[
    ("dictionary", "dict"),
    ("gb2312han", "gb2312"),
    ("gregorian", "gregory"),
    ("no", "false"),
    ("non-ignorable", "noignore"),
    ("phonebook", "phonebk"),
    ("primary", "level1"),
    ("quaternary", "level4"),
    ("secondary", "level2"),
    ("tertiary", "level3"),
    ("traditional", "trad"),
    ("yes", "true"),
];
/// Three-letter codes ICU replaces by the two-letter code of the same language.
const LANGUAGES: &[(&str, &str)] = &[
    ("ces", "cs"),
    ("dan", "da"),
    ("deu", "de"),
    ("ell", "el"),
    ("eng", "en"),
    ("fin", "fi"),
    ("fra", "fr"),
    ("ita", "it"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("nld", "nl"),
    ("pol", "pl"),
    ("por", "pt"),
    ("rus", "ru"),
    ("spa", "es"),
    ("swe", "sv"),
    ("tur", "tr"),
    ("zho", "zh"),
];

fn replaced<'a>(table: &[(&str, &'static str)], word: &'a str) -> &'a str {
    table.iter().find(|(from, _)| *from == word).map_or(word, |(_, to)| to)
}

/// The language subtag of an ICU locale name in either spelling (`uloc_getLanguage`).
fn icu_language(locale: &str) -> String {
    let language: String = locale.chars().take_while(|c| !matches!(c, '-' | '_' | '.' | '@')).collect();
    let language = language.to_ascii_lowercase();
    match replaced(LANGUAGES, &language) {
        "root" => String::new(),
        language => language.to_string(),
    }
}

/// `uloc_toLanguageTag` in strict mode: the BCP 47 form of an ICU locale name, `None` when it is not
/// well-formed.
fn language_tag(locale: &str) -> Option<String> {
    let (name, keywords) = locale.split_once('@').unwrap_or((locale, ""));
    if locale.ends_with('@') {
        return None;
    }
    let name = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    let mut subtags = name.split(['_', '-']).peekable();
    let alphabetic = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    let alphanumeric = |s: &str| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric());

    let mut tag = match subtags.peek() {
        Some(&"x") => "und".to_string(),
        _ => match subtags.next().unwrap_or_default() {
            "" | "root" => "und".to_string(),
            l if alphabetic(l) && matches!(l.len(), 2..=3 | 5..=8) => replaced(LANGUAGES, l).to_string(),
            _ => return None,
        },
    };
    if let Some(script) = subtags.next_if(|s| s.len() == 4 && alphabetic(s)) {
        let (first, rest) = script.split_at(1);
        tag.extend(["-", &first.to_ascii_uppercase(), rest]);
    }
    let digits = |s: &str| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(region) = subtags.next_if(|s| (s.len() == 2 && alphabetic(s)) || digits(s)) {
        tag.extend(["-", &region.to_ascii_uppercase()]);
    } else if subtags.next_if_eq(&"").is_some() && subtags.peek().is_none() {
        return None;
    }

    // Settings of the `u` extension: `(key, value)`.
    let mut settings: Vec<(String, String)> = Vec::new();
    let variant = |s: &str| {
        alphanumeric(s) && (s.len() >= 5 || (s.len() == 4 && s.starts_with(|c: char| c.is_ascii_digit())))
    };
    while let Some(v) = subtags.next_if(|s| variant(s)) {
        match v {
            "posix" => settings.push(("va".into(), "posix".into())),
            _ => tag.extend(["-", v]),
        }
    }
    let mut private = String::new();
    while let Some(singleton) = subtags.next() {
        if singleton.len() != 1 || !alphanumeric(singleton) {
            return None;
        }
        let mut members = Vec::new();
        while let Some(m) = subtags.next_if(|s| singleton == "x" || s.len() != 1) {
            members.push(m);
        }
        if members.is_empty() || !members.iter().all(|m| alphanumeric(m)) {
            return None;
        }
        match singleton {
            "x" => private = format!("-x-{}", members.join("-")),
            "u" => {
                for m in members {
                    match settings.last_mut() {
                        _ if m.len() == 2 => settings.push((m.to_string(), String::new())),
                        Some((_, value)) if value.is_empty() => value.push_str(m),
                        Some((_, value)) => value.extend(["-", m]),
                        None => return None,
                    }
                }
            }
            _ => tag.extend(["-", singleton, "-", &members.join("-")]),
        }
    }
    for keyword in keywords.split(';').filter(|_| !keywords.is_empty()) {
        let (key, value) = keyword.split_once('=')?;
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim().to_ascii_lowercase());
        let short = replaced(KEYWORDS, &key);
        if short.len() != 2 || value.is_empty() {
            return None;
        }
        settings.push((short.to_string(), replaced(KEYWORD_VALUES, &value).to_string()));
    }
    settings.sort();
    if !settings.is_empty() {
        tag.push_str("-u");
    }
    for (key, value) in &settings {
        tag.extend(["-", key]);
        if !matches!(value.as_str(), "" | "true" | "yes") {
            tag.extend(["-", value]);
        }
    }
    tag.push_str(&private);
    Some(tag)
}

impl CatalogTxn<'_> {
    /// What the setting `icu_validation_level` does with a doubtful ICU locale.
    fn report_icu_locale(&mut self, problem: PgError) -> Result<()> {
        match self.env()?.icu_validation_level() {
            None => Ok(()),
            Some(Severity::Error) => Err(problem),
            Some(level) => {
                self.notice(problem.with_severity(level));
                Ok(())
            }
        }
    }

    /// PG `icu_language_tag` and the notice of its callers: the standard spelling of an ICU locale name, or the
    /// name itself when ICU cannot read it.
    pub(super) fn icu_standard_form(&mut self, locale: String) -> Result<String> {
        match language_tag(&locale) {
            Some(tag) if tag == locale => Ok(locale),
            Some(tag) => {
                self.notice(PgError::notice(format!("using standard form \"{tag}\" for ICU locale \"{locale}\"")));
                Ok(tag)
            }
            None => {
                let e = format!("could not convert locale name \"{locale}\" to language tag: U_ILLEGAL_ARGUMENT_ERROR");
                self.report_icu_locale(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e))?;
                Ok(locale)
            }
        }
    }

    /// PG `icu_validate_locale`: whether ICU knows the language.
    pub(super) fn check_icu_language(&mut self, locale: &str) -> Result<()> {
        let language = icu_language(locale);
        let known = matches!(language.as_str(), "" | "und")
            || builtin::COLLATIONS.iter().filter(|c| c.provider == b'i').filter_map(|c| c.locale).any(|l| icu_language(l) == language);
        if !known {
            let e = format!("ICU locale \"{locale}\" has unknown language \"{language}\"");
            self.report_icu_locale(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e).with_hint(
                "To disable ICU locale validation, set the parameter \"icu_validation_level\" to \"disabled\".",
            ))?;
        }
        // PostgreSQL opens the collator here, whatever the validation level is.
        pgarbor_types::text::collate::check_settings(locale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_tags_have_the_standard_spelling() {
        for (name, tag) in [
            ("", "und"),
            ("root", "und"),
            ("EN", "en"),
            ("eng", "en"),
            ("en_US.utf8", "en-US"),
            ("zh_Hans_CN", "zh-Hans-CN"),
            ("de-DE-1996", "de-DE-1996"),
            ("en_US_POSIX", "en-US-u-va-posix"),
            ("x-foo", "und-x-foo"),
            ("und-u-kn-true", "und-u-kn"),
            ("en-u-kn-false-ks-level1", "en-u-kn-false-ks-level1"),
            ("de_DE@collation=phonebook", "de-DE-u-co-phonebk"),
            ("@colStrength=primary", "und-u-ks-level1"),
            ("en_US@colNumeric=yes;colCaseFirst=upper", "en-US-u-kf-upper-kn"),
            ("sr_Latn_RS_REVISED@currency=USD", "sr-Latn-RS-revised-u-cu-usd"),
        ] {
            assert_eq!(language_tag(name).as_deref(), Some(tag), "{name}");
        }
        for name in ["C", "1", "en-us-x", "de__phonebook", "en_US@foo=bar", "de_DE@euro", "a-DE"] {
            assert_eq!(language_tag(name), None, "{name}");
        }
    }

    #[test]
    fn libc_names_are_case_sensitive_but_their_codesets_are_not() {
        assert_eq!(libc_locale("POSIX"), Some("C"));
        assert_eq!(libc_locale("en_US.UTF-8"), Some("en_US.UTF-8"));
        for name in ["c", "posix", "en_US", "en_us.utf8", "C.latin1", "C."] {
            assert_eq!(libc_locale(name), None, "{name}");
        }
    }
}
