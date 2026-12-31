//! Option parsing for CREATE and ALTER PUBLICATION (`parse_publication_options`).

use super::super::ext_operator::def_string;
use super::super::ext_spec::DefItem;
use super::super::range_type::conflicting_options;
use pgarbor_common::{PgError, Result, SqlState};

/// The options a WITH list names. `None` means the option was not written, so ALTER keeps the
/// stored value and CREATE uses the default. `actions` is in the order insert, update, delete,
/// truncate.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GivenOptions {
    pub actions: Option<[bool; 4]>,
    pub via_partition_root: Option<bool>,
    pub generated_stored: Option<bool>,
}

/// `defGetBoolean`: a missing value means true; otherwise the usual boolean spellings.
fn def_bool(d: &DefItem) -> Result<bool> {
    let text = match &d.value {
        None => return Ok(true),
        Some(_) => def_string(d)?.to_ascii_lowercase(),
    };
    match text.as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a Boolean value", d.name))),
    }
}

/// `SplitIdentifierString` over a `publish` list: comma-separated identifiers, folded to lower
/// case unless double-quoted.
fn split_identifiers(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if rest.is_empty() {
        return Some(out);
    }
    loop {
        if let Some(mut quoted) = rest.strip_prefix('"') {
            let mut item = String::new();
            loop {
                let end = quoted.find('"')?;
                item.push_str(&quoted[..end]);
                quoted = &quoted[end + 1..];
                match quoted.strip_prefix('"') {
                    Some(more) => {
                        item.push('"');
                        quoted = more;
                    }
                    None => break,
                }
            }
            out.push(item);
            rest = quoted;
        } else {
            let end = rest.find(|c: char| c == ',' || c.is_ascii_whitespace()).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            out.push(rest[..end].to_ascii_lowercase());
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.is_empty() {
            return Some(out);
        }
        rest = rest.strip_prefix(',')?.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.is_empty() {
            return None;
        }
    }
}

/// `parse_publication_options`: the WITH list of CREATE and ALTER PUBLICATION.
pub(crate) fn parse_publication_options(defs: &[DefItem]) -> Result<GivenOptions> {
    let mut opts = GivenOptions::default();
    for d in defs {
        match d.name.as_str() {
            "publish" => {
                if opts.actions.is_some() {
                    return Err(conflicting_options(d));
                }
                // Only the listed actions are published.
                let mut actions = [false; 4];
                let text = def_string(d)?;
                let Some(names) = split_identifiers(&text) else {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid list syntax in parameter \"publish\""));
                };
                for name in names {
                    let slot = match name.as_str() {
                        "insert" => 0,
                        "update" => 1,
                        "delete" => 2,
                        "truncate" => 3,
                        _ => {
                            return Err(PgError::new(
                                SqlState::SYNTAX_ERROR,
                                format!("unrecognized value for publication option \"publish\": \"{name}\""),
                            ))
                        }
                    };
                    actions[slot] = true;
                }
                opts.actions = Some(actions);
            }
            "publish_via_partition_root" => {
                if opts.via_partition_root.is_some() {
                    return Err(conflicting_options(d));
                }
                opts.via_partition_root = Some(def_bool(d)?);
            }
            "publish_generated_columns" => {
                if opts.generated_stored.is_some() {
                    return Err(conflicting_options(d));
                }
                let value = if d.value.is_some() { def_string(d)? } else { String::new() };
                opts.generated_stored = Some(match value.to_ascii_lowercase().as_str() {
                    "none" => false,
                    "stored" => true,
                    _ => {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            format!("invalid value for publication parameter \"publish_generated_columns\": \"{value}\""),
                        )
                        .with_detail("Valid values are \"none\" and \"stored\"."))
                    }
                });
            }
            other => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("unrecognized publication parameter: \"{other}\""),
                ))
            }
        }
    }
    Ok(opts)
}

/// `publish_via_partition_root` of a CREATE PUBLICATION WITH list, which decides what a row filter or
/// column list may name before the publication exists.
pub fn via_partition_root(defs: &[DefItem]) -> Result<bool> {
    Ok(parse_publication_options(defs)?.via_partition_root.unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddl::ext_spec::DefVal;

    fn opt(name: &str, value: Option<&str>) -> DefItem {
        DefItem { name: name.into(), value: value.map(|v| DefVal::Str(v.into())), pos: None, arg_pos: None }
    }

    #[test]
    fn no_options_means_nothing_given() {
        assert_eq!(parse_publication_options(&[]).unwrap(), GivenOptions::default());
    }

    #[test]
    fn publish_list_records_only_listed_actions() {
        let given = parse_publication_options(&[opt("publish", Some("Insert, UPDATE"))]).unwrap();
        assert_eq!(given.actions, Some([true, true, false, false]));
    }

    #[test]
    fn unknown_publish_action_is_a_syntax_error() {
        let e = parse_publication_options(&[opt("publish", Some("cluster, vacuum"))]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "unrecognized value for publication option \"publish\": \"cluster\"");
    }

    #[test]
    fn unknown_parameter_is_named() {
        let e = parse_publication_options(&[opt("foo", None)]).unwrap_err();
        assert_eq!(e.message, "unrecognized publication parameter: \"foo\"");
    }

    #[test]
    fn generated_columns_accept_none_and_stored_only() {
        let stored = parse_publication_options(&[opt("publish_generated_columns", Some("stored"))]).unwrap();
        assert_eq!(stored.generated_stored, Some(true));
        let e = parse_publication_options(&[opt("publish_generated_columns", None)]).unwrap_err();
        assert_eq!(e.message, "invalid value for publication parameter \"publish_generated_columns\": \"\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are \"none\" and \"stored\"."));
    }
}
