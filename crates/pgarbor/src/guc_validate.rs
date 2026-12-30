use super::*;

// ---------------------------------------------------------------------------------------------
// Lookup and validation helpers
// ---------------------------------------------------------------------------------------------

/// A custom (placeholder) parameter name: contains a dot and is not a built-in.
pub(super) fn is_placeholder_name(name: &str) -> bool {
    name.contains('.') && find_def(name).is_none()
}

/// guc.c `valid_custom_variable_name`: two or more simple identifiers separated by dots, else 42602.
pub(super) fn check_custom_name(name: &str) -> Result<()> {
    let mut saw_sep = false;
    let mut name_start = true;
    let mut valid = true;
    for c in name.chars() {
        if c == '.' {
            if name_start {
                valid = false;
                break;
            }
            saw_sep = true;
            name_start = true;
        } else if c.is_ascii_alphabetic() || c == '_' || !c.is_ascii() {
            name_start = false;
        } else if !name_start && (c.is_ascii_digit() || c == '$') {
        } else {
            valid = false;
            break;
        }
    }
    if valid && !name_start && saw_sep {
        return Ok(());
    }
    Err(PgError::new(SqlState::INVALID_NAME, format!("invalid configuration parameter name \"{name}\""))
        .with_detail("Custom parameter names must be two or more simple identifiers separated by dots."))
}

/// A custom parameter about to be given a value: its prefix must not belong to a loaded library.
pub(super) fn check_new_custom_name(inner: &GucInner, name: &str) -> Result<()> {
    check_custom_name(name)?;
    let Some((prefix, _)) = name.split_once('.') else { return Ok(()) };
    let reserved = inner.reserved_prefixes.iter().find(|p| p.eq_ignore_ascii_case(prefix));
    match reserved {
        Some(reserved) if !inner.placeholders.contains_key(&name.to_ascii_lowercase()) && !is_library_setting(name) => Err(invalid_reserved_name(name)
            .with_detail(format!("\"{reserved}\" is a reserved prefix."))),
        _ => Ok(()),
    }
}

/// `check_temp_buffers` (`storage/buffer/localbuf.c`).
pub(super) fn check_temp_buffers(inner: &GucInner, idx: usize, value: &str) -> Result<()> {
    let slot = &inner.slots[idx];
    if !inner.temp_buffers_used || slot.def.name != "temp_buffers" || slot.value == value {
        return Ok(());
    }
    Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"temp_buffers\": \"{value}\""))
        .with_detail("\"temp_buffers\" cannot be changed after any temporary tables have been accessed in the session."))
}

/// `check_log_stats` / `check_individual_log_stats` (`tcop/postgres.c:3573-3597`):
/// `log_statement_stats` is mutually exclusive with `log_parser_stats`,
/// `log_planner_stats`, and `log_executor_stats`.
pub(super) fn check_log_stats(inner: &GucInner, idx: usize, value: &str) -> Result<()> {
    if value != "on" {
        return Ok(());
    }
    let name = inner.slots[idx].def.name;
    let is_on = |other: &str| {
        lookup_opt(other)
            .and_then(|i| inner.slots.get(i))
            .is_some_and(|s| s.value == "on")
    };
    if name == "log_statement_stats"
        && (is_on("log_parser_stats") || is_on("log_planner_stats") || is_on("log_executor_stats"))
    {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"log_statement_stats\": \"{value}\""),
        )
        .with_detail(
            "Cannot enable \"log_statement_stats\" when \"log_parser_stats\", \"log_planner_stats\", or \"log_executor_stats\" is true.",
        ));
    }
    if matches!(name, "log_parser_stats" | "log_planner_stats" | "log_executor_stats")
        && is_on("log_statement_stats")
    {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{name}\": \"{value}\""),
        )
        .with_detail("Cannot enable parameter when \"log_statement_stats\" is true."));
    }
    Ok(())
}

const AUTO_EXPLAIN_FORMATS: &[&str] = &["text", "xml", "json", "yaml"];
const AUTO_EXPLAIN_LEVELS: &[&str] = &[
    "debug5", "debug4", "debug3", "debug2", "debug1", "info", "notice", "warning", "log",
];

/// PostgreSQL 18.7 `contrib/auto_explain` custom GUCs registered by `LOAD 'auto_explain'`.
pub(super) const AUTO_EXPLAIN_DEFS: &[GucDef] = &[
    GucDef {
        name: "auto_explain.log_min_duration",
        category: "Customized Options",
        short_desc: "Sets the minimum execution time above which plans will be logged.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Int,
        unit: "ms",
        min_val: "-1",
        max_val: "2147483647",
        enumvals: &[],
        boot_val: "-1",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_analyze",
        category: "Customized Options",
        short_desc: "Use EXPLAIN ANALYZE for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_verbose",
        category: "Customized Options",
        short_desc: "Use EXPLAIN VERBOSE for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_buffers",
        category: "Customized Options",
        short_desc: "Log buffers usage.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_format",
        category: "Customized Options",
        short_desc: "EXPLAIN format to be used for plan logging.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Enum,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: AUTO_EXPLAIN_FORMATS,
        boot_val: "text",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_nested_statements",
        category: "Customized Options",
        short_desc: "Log nested statements.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Bool,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: &[],
        boot_val: "off",
        report: false,
    },
    GucDef {
        name: "auto_explain.sample_rate",
        category: "Customized Options",
        short_desc: "Fraction of queries to process.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Real,
        unit: "",
        min_val: "0",
        max_val: "1",
        enumvals: &[],
        boot_val: "1",
        report: false,
    },
    GucDef {
        name: "auto_explain.log_level",
        category: "Customized Options",
        short_desc: "Log level for the plan.",
        extra_desc: "",
        context: GucContext::Superuser,
        vartype: GucType::Enum,
        unit: "",
        min_val: "",
        max_val: "",
        enumvals: AUTO_EXPLAIN_LEVELS,
        boot_val: "log",
        report: false,
    },
];

pub(super) fn find_auto_explain_def(name: &str) -> Option<&'static GucDef> {
    AUTO_EXPLAIN_DEFS.iter().find(|d| d.name.eq_ignore_ascii_case(name))
}

/// The settings PL/pgSQL and `auto_explain` define: reserving their prefix keeps their values,
/// and they can still be set.
pub(super) fn is_library_setting(name: &str) -> bool {
    const PLPGSQL: [&str; 5] = [
        "plpgsql.check_asserts",
        "plpgsql.extra_errors",
        "plpgsql.extra_warnings",
        "plpgsql.print_strict_params",
        "plpgsql.variable_conflict",
    ];
    PLPGSQL.iter().any(|known| known.eq_ignore_ascii_case(name)) || find_auto_explain_def(name).is_some()
}

/// What pgcrypto and loaded `auto_explain` require when setting their custom GUCs.
pub(super) fn check_library_value(inner: &GucInner, name: &str, value: Option<&str>) -> Result<()> {
    check_library_value_as(inner.auto_explain_loaded, name, value, &inner.rights)
}

pub(super) fn check_library_value_as(auto_explain_loaded: bool, name: &str, value: Option<&str>, rights: &ParameterRights) -> Result<()> {
    if name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
        check_superuser_context(name, rights)?;
        return match value {
            Some(value) if !["on", "off", "fips"].iter().any(|word| word.eq_ignore_ascii_case(value)) => {
                let message = format!("invalid value for parameter \"{name}\": \"{value}\"");
                Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message).with_hint("Available values: on, off, fips."))
            }
            _ => Ok(()),
        };
    }
    if auto_explain_loaded
        && let Some(def) = find_auto_explain_def(name) {
            check_superuser_context(def.name, rights)?;
            if let Some(value) = value {
                guc_value::normalize(def, value)?;
            }
        }
    Ok(())
}

pub(super) fn normalize_library_value(auto_explain_loaded: bool, name: &str, value: &str) -> Result<String> {
    if name.eq_ignore_ascii_case("pgcrypto.builtin_crypto_enabled") {
        return Ok(value.to_ascii_lowercase());
    }
    if auto_explain_loaded
        && let Some(def) = find_auto_explain_def(name) {
            return guc_value::normalize(def, value);
        }
    Ok(value.to_string())
}

pub(super) fn invalid_reserved_name(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_NAME, format!("invalid configuration parameter name \"{name}\""))
}

/// A custom parameter named in a stored setting (`ALTER ROLE` / `DATABASE` / `FUNCTION .. SET`). Its context is not
/// known, so PostgreSQL asks for the rights that a superuser-context parameter needs.
pub(super) fn check_stored_custom_name(inner: &GucInner, name: &str) -> Result<()> {
    check_new_custom_name(inner, name)?;
    check_superuser_context(name, &inner.rights)
}

/// A former parameter name that stands for its current one.
pub(super) fn is_old_name(name: &str) -> bool {
    parameter_acl_name(name) != name.to_ascii_lowercase()
}

/// Context check of a write (PG `set_config_option` permission checks). `startup` allows the
/// connection-start-only contexts.
pub(super) fn check_settable(inner: &GucInner, def: &GucDef, startup: bool) -> Result<()> {
    check_settable_as(def, startup, &inner.rights)
}

/// [`check_settable`] for a writer whose rights are given (stored entries are checked as superuser).
fn check_settable_as(def: &GucDef, startup: bool, rights: &ParameterRights) -> Result<()> {
    let name = def.name;
    match def.context {
        GucContext::Internal => {
            Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be changed")))
        }
        GucContext::Postmaster => Err(PgError::new(
            CANT_CHANGE_PARAM,
            format!("parameter \"{name}\" cannot be changed without restarting the server"),
        )),
        GucContext::Sighup => Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be changed now"))),
        GucContext::SuperuserBackend | GucContext::Backend => {
            if startup && def.context == GucContext::SuperuserBackend {
                check_superuser_context(name, rights)
            } else if startup {
                Ok(())
            } else {
                Err(PgError::new(CANT_CHANGE_PARAM, format!("parameter \"{name}\" cannot be set after connection start")))
            }
        }
        GucContext::Superuser => check_superuser_context(name, rights),
        GucContext::User => Ok(()),
    }
}

/// The `PGC_SUSET` permission check: a superuser-context parameter takes a superuser or the `SET` privilege.
fn check_superuser_context(name: &str, rights: &ParameterRights) -> Result<()> {
    if rights.may_set(name) {
        Ok(())
    } else {
        Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to set parameter \"{name}\""),
        ))
    }
}

/// Startup assignment shared by [`GucTable::apply_startup`] and [`GucTable::apply_stored`]: the context
/// check runs with `rights`, then the value is validated and stored as the session's reset value.
pub(super) fn apply_startup_as(inner: &mut GucInner, name: &str, value: &str, source: GucSource, rights: &ParameterRights) -> Result<()> {
    if is_placeholder_name(name) {
        check_new_custom_name(inner, name)?;
        check_library_value_as(inner.auto_explain_loaded, name, Some(value), rights)?;
        let value = normalize_library_value(inner.auto_explain_loaded, name, value)?;
        inner.placeholders.insert(name.to_ascii_lowercase(), Placeholder {
            value: value.clone(),
            reset: value,
        });
        inner.generation = inner.generation.wrapping_add(1);
        return Ok(());
    }
    let idx = lookup(inner, name)?;
    let def = inner.slots[idx].def;
    check_settable_as(def, true, rights)?;
    let text = validate_value(inner, idx, value)?;
    check_log_stats(inner, idx, &text)?;
    let slot = &mut inner.slots[idx];
    slot.value = text.clone();
    slot.reset_val = text;
    slot.reset_source = source;
    refresh_codec_if_encoding(inner, idx);
    set_source(inner, idx, source);
    Ok(())
}

/// `default_text_search_config` hook (ts_cat.c `check_default_text_search_config`). Only the builtin
/// `pg_catalog` configurations exist (CREATE TEXT SEARCH CONFIGURATION is unsupported), and PostgreSQL
/// stores the canonical `pg_catalog.<name>` form. Unquoted names fold to lower case; quoted
/// identifiers retain their case, including quoted schema names.
fn text_search_config_value(text: &str) -> Result<String> {
    // Sorted (binary search): the `pg_catalog` text search configurations of PostgreSQL 18.
    const BUILTIN_CONFIGS: &[&str] = &[
        "arabic", "armenian", "basque", "catalan", "danish", "dutch", "english", "estonian", "finnish", "french",
        "german", "greek", "hindi", "hungarian", "indonesian", "irish", "italian", "lithuanian", "nepali",
        "norwegian", "portuguese", "romanian", "russian", "serbian", "simple", "spanish", "swedish", "tamil",
        "turkish", "yiddish",
    ];
    fn identifiers(text: &str) -> Option<Vec<String>> {
        let mut chars = text.chars().peekable();
        let mut out = Vec::new();
        loop {
            while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) { chars.next(); }
            let mut name = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                loop {
                    match chars.next()? {
                        '"' if chars.peek() == Some(&'"') => { chars.next(); name.push('"'); }
                        '"' => break,
                        c => name.push(c),
                    }
                }
            } else {
                while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$' || !c.is_ascii()) {
                    name.push(chars.next()?.to_ascii_lowercase());
                }
            }
            if name.is_empty() { return None; }
            out.push(name);
            while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) { chars.next(); }
            match chars.next() {
                None => return Some(out),
                Some('.') if out.len() == 1 => {}
                _ => return None,
            }
        }
    }
    if let Some(parts) = identifiers(text) {
        let name = parts.last().map(String::as_str).unwrap_or("");
        if (parts.len() == 1 || parts[0] == "pg_catalog") && BUILTIN_CONFIGS.binary_search(&name).is_ok() {
            return Ok(format!("pg_catalog.{name}"));
        }
    }
    Err(PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("invalid value for parameter \"default_text_search_config\": \"{text}\""),
    ))
}

/// Validate and canonicalize a value for `def` (hooks by name, else `guc_value::normalize`).
/// `current` is the present SHOW-form value (`DateStyle` keeps the parts not mentioned).
pub(super) fn validate_value(inner: &GucInner, idx: usize, text: &str) -> Result<String> {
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
        return text_search_config_value(text);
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
pub(super) fn client_encoding_value(text: &str, server: i32) -> Result<String> {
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
pub(super) fn encoding_setting(inner: &GucInner, name: &str) -> Result<i32> {
    let value = &inner.slots[lookup(inner, name)?].value;
    encoding::encoding_id(value).ok_or_else(|| PgError::internal(format!("unknown encoding \"{value}\"")))
}

/// `transaction_isolation` / `default_transaction_isolation` hook (`core::IsolationLevel::parse`
/// with the parameter name of the variable being set).
pub(super) fn isolation_value(def: &GucDef, text: &str) -> Result<String> {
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
pub(super) fn clean_ascii(text: &str) -> String {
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
pub(super) fn parse_datestyle(text: &str, current: &str) -> Result<String> {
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
