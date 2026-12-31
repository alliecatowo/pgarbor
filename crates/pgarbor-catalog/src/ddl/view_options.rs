//! View reloption parsing and normalization helpers.
use crate::ddl::alter_column;
use crate::ddl::spec::ViewSpec;
use crate::errors;
use pgarbor_common::{PgError, Result, SqlState};

/// PG `parse_bool`: case-insensitive, surrounding blanks ignored, unique prefixes accepted.
pub(super) fn parse_pg_bool(value: &str) -> Option<bool> {
    let v = value.trim().to_ascii_lowercase();
    match v.as_str() {
        "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => Some(true),
        "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Split a `name=value` option; a bare `name` has no value.
fn split_option(opt: &str) -> (&str, Option<&str>) {
    match opt.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (opt, None),
    }
}

/// Validate one view option and return `(name, value)`. Booleans keep the text as written, like PG
/// reloptions (a bare name means `true`); `check_option` as `local`/`cascaded`.
/// Unknown names -> 22023 `unrecognized parameter`.
pub(super) fn normalize_view_option(name: &str, value: Option<&str>) -> Result<(String, String)> {
    match name {
        "security_barrier" | "security_invoker" => {
            let raw = value.unwrap_or("true");
            match parse_pg_bool(raw) {
                Some(_) => Ok((name.to_string(), raw.to_string())),
                None => Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for boolean option \"{name}\": {raw}"),
                )),
            }
        }
        "check_option" => {
            let raw = value.unwrap_or("");
            let lower = raw.to_ascii_lowercase();
            if lower == "local" || lower == "cascaded" {
                Ok((name.to_string(), lower))
            } else {
                Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for enum option \"check_option\": {raw}"),
                )
                .with_detail("Valid values are \"local\" and \"cascaded\"."))
            }
        }
        _ => Err(errors::unrecognized_parameter(name)),
    }
}

/// Upsert `(name, value)`: an existing entry keeps its position.
pub(super) fn upsert(entries: &mut Vec<(String, String)>, name: String, value: String) {
    if let Some(pos) = entries.iter().position(|(n, _)| n.as_str() == name.as_str()) {
        entries[pos].1 = value;
    } else {
        entries.push((name, value));
    }
}

/// Validate `WITH (...)` / `SET (...)` view options in the given order. A repeated name is
/// 22023 `parameter "x" specified more than once`.
pub(super) fn parse_view_options(options: &[String]) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(options.len());
    for opt in options {
        let (name, value) = split_option(opt);
        if out.iter().any(|(n, _)| n.as_str() == name) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        let (n, v) = normalize_view_option(name, value)?;
        out.push((n, v));
    }
    Ok(out)
}

/// The stored `reloptions` of a relation as `(name, value)` pairs (bare names read as `true`).
pub(super) fn existing_entries(options: &[String]) -> Vec<(String, String)> {
    options
        .iter()
        .map(|o| {
            let (n, v) = split_option(o);
            (n.to_string(), v.unwrap_or("true").to_string())
        })
        .collect()
}

pub(super) fn render_options(entries: &[(String, String)]) -> Vec<String> {
    entries.iter().map(|(n, v)| format!("{n}={v}")).collect()
}

/// `ViewDef::check_option` mirror of the `check_option` entry.
pub(super) fn check_option_of(entries: &[(String, String)]) -> Option<String> {
    entries.iter().find(|(n, _)| n.as_str() == "check_option").map(|(_, v)| v.clone())
}

/// Options and check option of a new view; materialized views use heap reloptions.
pub(super) fn view_options(spec: &ViewSpec) -> Result<(Vec<String>, Option<String>)> {
    if spec.materialized {
        if spec.check_option.is_some() {
            return Err(errors::unrecognized_parameter("check_option"));
        }
        return Ok((alter_column::merge_heap_options(&[], &spec.options, &[])?, None));
    }
    let mut entries = parse_view_options(&spec.options)?;
    if let Some(co) = &spec.check_option {
        let (n, v) = normalize_view_option("check_option", Some(co.as_str()))?;
        upsert(&mut entries, n, v);
    }
    let check = check_option_of(&entries);
    Ok((render_options(&entries), check))
}
