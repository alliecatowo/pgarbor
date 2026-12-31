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

#[path = "guc_validate_values.rs"]
mod guc_validate_values;
pub(super) use guc_validate_values::{encoding_setting, validate_value};
#[cfg(test)]
pub(super) use guc_validate_values::{
    clean_ascii, client_encoding_value, isolation_value, parse_datestyle,
};
