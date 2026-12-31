use super::super::*;

/// Validate and canonicalize a value for `def` (hooks by name, else `guc_value::normalize`).
/// `current` is the present SHOW-form value (`DateStyle` keeps the parts not mentioned).
pub(in crate::guc) fn validate_value(inner: &GucInner, idx: usize, text: &str) -> Result<String> {
    let (def, current) = (inner.slots[idx].def, inner.slots[idx].value.as_str());
    let name = def.name;
    if name.eq_ignore_ascii_case("DateStyle") {
        return parse_datestyle(text, current);
    }
    if name.eq_ignore_ascii_case("TimeZone") {
        return timezone_value(text);
    }
    if name.eq_ignore_ascii_case("log_timezone") {
        return log_timezone_value(text);
    }
    if name.eq_ignore_ascii_case("timezone_abbreviations") {
        return timezone_abbreviations_value(text);
    }
    if name.eq_ignore_ascii_case("client_encoding") {
        return client_encoding_value(text, encoding_setting(inner, "server_encoding")?);
    }
    if name.eq_ignore_ascii_case("default_text_search_config") {
        return super::text_search_config_value(text);
    }
    if name.eq_ignore_ascii_case("transaction_isolation") || name.eq_ignore_ascii_case("default_transaction_isolation") {
        return isolation_value(def, text);
    }
    if name.eq_ignore_ascii_case("createrole_self_grant") {
        check_key_words(def, text, &["set", "inherit"])?;
    }
    if name.eq_ignore_ascii_case("output_plugin_libraries") {
        check_list_syntax(def, text)?;
    }
    if name.eq_ignore_ascii_case("log_connections") {
        let _ = crate::guc_derive::parse_log_connections(text)?;
    }
    let value = guc_value::normalize(def, text)?;
    // PG `check_default_with_oids`: tables cannot be declared WITH OIDS, so only `off` is accepted.
    if name.eq_ignore_ascii_case("default_with_oids") && value == "on" {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "tables declared WITH OIDS are not supported"));
    }
    if name.eq_ignore_ascii_case("application_name") {
        return Ok(clean_ascii(&value));
    }
    Ok(value)
}

/// The hook of a list of names that only has its syntax checked (PG `check_output_plugin_libraries`): the
/// plugins themselves are not looked for.
fn check_list_syntax(def: &GucDef, text: &str) -> Result<()> {
    match pgarbor_catalog::search_path::split_identifier_string(text) {
        Some(_) => Ok(()),
        None => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{text}\"", def.name))
            .with_detail("List syntax is invalid.")),
    }
}

/// The hook of a setting that lists key words (PG `check_createrole_self_grant`).
fn check_key_words(def: &GucDef, text: &str, words: &[&str]) -> Result<()> {
    let invalid = |detail: String| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{text}\"", def.name))
            .with_detail(detail)
    };
    let list = pgarbor_catalog::search_path::split_identifier_string(text)
        .ok_or_else(|| invalid("List syntax is invalid.".to_string()))?;
    match list.iter().find(|item| !words.iter().any(|w| item.eq_ignore_ascii_case(w))) {
        Some(item) => Err(invalid(format!("Unrecognized key word: \"{item}\"."))),
        None => Ok(()),
    }
}

/// `TimeZone` hook: the types crate resolves the zone and its SHOW form is returned. The keywords
/// `LOCAL` and `DEFAULT` never get here; the same words as strings are zone names.
fn timezone_value(text: &str) -> Result<String> {
    let setting = parse_timezone_setting(text)?;
    Ok(setting_display(&setting))
}

/// `log_timezone` hook (PG `check_log_timezone`): same validation as `TimeZone`, reporting
/// parameter name `"log_timezone"` with SQLSTATE `22023`.
fn log_timezone_value(text: &str) -> Result<String> {
    let setting = parse_timezone_setting(text).map_err(|mut e| {
        e.sqlstate = SqlState::INVALID_PARAMETER_VALUE;
        e.message = e.message.replacen("\"TimeZone\"", "\"log_timezone\"", 1);
        e
    })?;
    Ok(setting_display(&setting))
}

/// `timezone_abbreviations` hook: accept the built-in PG 18.7 sets and store the canonical name.
fn timezone_abbreviations_value(text: &str) -> Result<String> {
    pgarbor_types::context::TzAbbrevSet::parse(text)
        .map(|set| set.canonical_name().to_string())
        .ok_or_else(|| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"timezone_abbreviations\": \"{text}\""),
            )
        })
}

/// `client_encoding` hook (PG `check_client_encoding`): the canonical name of an encoding that the server can
/// convert to and from the database's.
pub(in crate::guc) fn client_encoding_value(text: &str, server: i32) -> Result<String> {
    let invalid = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"client_encoding\": \"{text}\""),
        )
    };
    let client = encoding::encoding_id(text).ok_or_else(invalid)?;
    let (from, to) = (encoding::name_of(client), encoding::name_of(server));
    encoding::check_client_encoding(client, server)
        .map_err(|_| {
            let mut e = invalid().with_detail(format!("Conversion between {from} and {to} is not supported."));
            e.sqlstate = SqlState::FEATURE_NOT_SUPPORTED;
            e
        })?;
    Ok(from.to_string())
}

/// `pg_enc` number of the encoding that the setting `name` holds.
pub(in crate::guc) fn encoding_setting(inner: &GucInner, name: &str) -> Result<i32> {
    let value = &inner.slots[lookup(inner, name)?].value;
    encoding::encoding_id(value).ok_or_else(|| PgError::internal(format!("unknown encoding \"{value}\"")))
}

/// `transaction_isolation` / `default_transaction_isolation` hook (`core::IsolationLevel::parse`
/// with the parameter name of the variable being set).
pub(in crate::guc) fn isolation_value(def: &GucDef, text: &str) -> Result<String> {
    match IsolationLevel::parse(text) {
        Ok(level) => Ok(level.as_pg_str().to_string()),
        Err(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{}\": \"{text}\"", def.name),
        )
        .with_hint("Available values: serializable, repeatable read, read committed, read uncommitted.")),
    }
}

/// `application_name` hook: each non-printable (or non-ASCII) byte becomes `?` (PG `pg_clean_ascii`).
pub(in crate::guc) fn clean_ascii(text: &str) -> String {
    text.bytes().map(|b| if (0x20..0x7f).contains(&b) { b as char } else { '?' }).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DsStyle {
    Iso,
    Sql,
    Postgres,
    German,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DsOrder {
    Ymd,
    Dmy,
    Mdy,
}

impl DsStyle {
    fn as_str(self) -> &'static str {
        match self {
            DsStyle::Iso => "ISO",
            DsStyle::Sql => "SQL",
            DsStyle::Postgres => "Postgres",
            DsStyle::German => "German",
        }
    }
}

impl DsOrder {
    fn as_str(self) -> &'static str {
        match self {
            DsOrder::Ymd => "YMD",
            DsOrder::Dmy => "DMY",
            DsOrder::Mdy => "MDY",
        }
    }
}

fn ds_style_word(word: &str) -> Option<DsStyle> {
    match word {
        "iso" => Some(DsStyle::Iso),
        "sql" => Some(DsStyle::Sql),
        "postgres" => Some(DsStyle::Postgres),
        "german" => Some(DsStyle::German),
        _ => None,
    }
}

fn ds_order_word(word: &str) -> Option<DsOrder> {
    match word {
        "ymd" => Some(DsOrder::Ymd),
        "dmy" | "european" | "euro" => Some(DsOrder::Dmy),
        "mdy" | "us" | "noneuropean" | "noneuro" => Some(DsOrder::Mdy),
        _ => None,
    }
}

/// Words of a list value: separated by commas or whitespace.
fn ds_words<'a>(text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|w| !w.is_empty())
}

fn ds_conflict(text: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"DateStyle\": \"{text}\""))
        .with_detail("Conflicting \"datestyle\" specifications.")
}

/// `DateStyle` hook (PG `check_datestyle`): `ISO|SQL|Postgres|German` and `MDY|DMY|YMD` (with the
/// synonyms `US`, `NonEuropean`, `European`, `Euro`, `DEFAULT`), in any order. Parts not mentioned keep
/// the current value; `German` without an explicit order implies `DMY`. Stored as `Style, Order`.
pub(in crate::guc) fn parse_datestyle(text: &str, current: &str) -> Result<String> {
    let mut style = DsStyle::Iso;
    let mut order = DsOrder::Mdy;
    for word in ds_words(current) {
        let lower = word.to_ascii_lowercase();
        if let Some(s) = ds_style_word(&lower) {
            style = s;
        } else if let Some(o) = ds_order_word(&lower) {
            order = o;
        }
    }

    let mut have_style: Option<DsStyle> = None;
    let mut have_order: Option<DsOrder> = None;
    for word in ds_words(text) {
        let lower = word.to_ascii_lowercase();
        if lower == "default" {
            if have_style.is_none() {
                have_style = Some(DsStyle::Iso);
            }
            if have_order.is_none() {
                have_order = Some(DsOrder::Mdy);
            }
        } else if let Some(s) = ds_style_word(&lower) {
            if have_style.is_some_and(|prev| prev != s) {
                return Err(ds_conflict(text));
            }
            have_style = Some(s);
        } else if let Some(o) = ds_order_word(&lower) {
            if have_order.is_some_and(|prev| prev != o) {
                return Err(ds_conflict(text));
            }
            have_order = Some(o);
        } else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"DateStyle\": \"{text}\""),
            )
            .with_detail(format!("Unrecognized key word: \"{lower}\".")));
        }
    }

    if let Some(s) = have_style {
        style = s;
        if s == DsStyle::German && have_order.is_none() {
            order = DsOrder::Dmy;
        }
    }
    if let Some(o) = have_order {
        order = o;
    }
    Ok(format!("{}, {}", style.as_str(), order.as_str()))
}
