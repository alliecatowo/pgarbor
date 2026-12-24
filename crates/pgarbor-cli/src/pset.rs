//! `\pset` of the shell: psql 18 `command.c` (`do_pset`, `printPsetInfo`, `pset_value_string`) and
//! the value parsers of `variables.c` (`ParseVariableBool`, `ParseVariableNum`,
//! `PsqlVarEnumError`). Setting an option changes the [`Display`]; the messages are psql's, with
//! the same stdout lines for a query and the same stderr lines for a bad value.
//!
//! psql prints the state after a successful `\pset NAME VALUE` only for the options whose setter
//! falls through to the info call (`footer`, `numericlocale`, `tuples_only` and `t` print nothing
//! when given a value). Errors are returned as the message psql writes to stderr.
use crate::display::{Display, PagerMode};
use crate::table::{Expanded, Format, LineStyle, Separator, UniRule, XHeaderWidth};

/// The options `\pset` with no argument lists, in psql's order.
pub const LISTED: [&str; 22] = [
    "border",
    "columns",
    "csv_fieldsep",
    "expanded",
    "fieldsep",
    "fieldsep_zero",
    "footer",
    "format",
    "linestyle",
    "null",
    "numericlocale",
    "pager",
    "pager_min_lines",
    "recordsep",
    "recordsep_zero",
    "tableattr",
    "title",
    "tuples_only",
    "unicode_border_linestyle",
    "unicode_column_linestyle",
    "unicode_header_linestyle",
    "xheader_width",
];

/// `\pset NAME [VALUE]`: set the option (when a value is given) and return the lines psql prints
/// on stdout. `Err` is the message for stderr.
pub fn run(display: &mut Display, param: &str, value: Option<&str>) -> Result<String, String> {
    if param.is_empty() {
        let mut out = String::new();
        for name in LISTED {
            out.push_str(&format!("{name:<24} {}\n", value_string(display, name)));
        }
        return Ok(out);
    }
    let printed = set(display, param, value)?;
    Ok(if printed { info(display, param) } else { String::new() })
}

/// Apply one `\pset`. Returns whether psql prints the state afterwards.
fn set(display: &mut Display, param: &str, value: Option<&str>) -> Result<bool, String> {
    let style = &mut display.style;
    match param {
        "format" => {
            if let Some(value) = value {
                style.format = parse_format(value)?;
            }
        }
        "linestyle" => {
            if let Some(value) = value {
                style.line_style = match prefix_of(value, &["ascii", "old-ascii", "unicode"]) {
                    Some(0) => LineStyle::Ascii,
                    Some(1) => LineStyle::OldAscii,
                    Some(_) => LineStyle::Unicode,
                    None => return Err("\\pset: allowed line styles are ascii, old-ascii, unicode".to_string()),
                };
            }
        }
        "unicode_border_linestyle" | "unicode_column_linestyle" | "unicode_header_linestyle" => {
            if let Some(value) = value {
                let rule = match prefix_of(value, &["single", "double"]) {
                    Some(0) => UniRule::Single,
                    Some(_) => UniRule::Double,
                    None => {
                        let kind = match param {
                            "unicode_border_linestyle" => "border",
                            "unicode_column_linestyle" => "column",
                            _ => "header",
                        };
                        return Err(format!("\\pset: allowed Unicode {kind} line styles are single, double"));
                    }
                };
                match param {
                    "unicode_border_linestyle" => style.unicode_border = rule,
                    "unicode_column_linestyle" => style.unicode_column = rule,
                    _ => style.unicode_header = rule,
                }
            }
        }
        "border" => {
            if let Some(value) = value {
                style.border = atoi(value) as u16;
            }
        }
        "x" | "expanded" | "vertical" => {
            if let Some(value) = value {
                style.expanded = if value.eq_ignore_ascii_case("auto") {
                    Expanded::Auto
                } else {
                    match parse_bool(value, None) {
                        Some(true) => Expanded::On,
                        Some(false) => Expanded::Off,
                        None => return Err(enum_error(param, value, "on, off, auto")),
                    }
                };
            } else {
                style.expanded = if style.expanded == Expanded::Off { Expanded::On } else { Expanded::Off };
            }
        }
        "xheader_width" => {
            if let Some(value) = value {
                style.xheader_width = if value.eq_ignore_ascii_case("full") {
                    XHeaderWidth::Full
                } else if value.eq_ignore_ascii_case("column") {
                    XHeaderWidth::Column
                } else if value.eq_ignore_ascii_case("page") {
                    XHeaderWidth::Page
                } else {
                    let number = atoi(value);
                    if number == 0 {
                        return Err("\\pset: allowed xheader_width values are \"full\" (default), \"column\", \"page\", or a number specifying the exact width".to_string());
                    }
                    XHeaderWidth::Exact(number)
                };
            }
        }
        "csv_fieldsep" => {
            if let Some(value) = value {
                let bytes = value.as_bytes();
                if bytes.len() != 1 {
                    return Err("\\pset: csv_fieldsep must be a single one-byte character".to_string());
                }
                if matches!(bytes[0], b'"' | b'\n' | b'\r') {
                    return Err("\\pset: csv_fieldsep cannot be a double quote, a newline, or a carriage return".to_string());
                }
                style.csv_field_sep = bytes[0];
            }
        }
        "numericlocale" => {
            if let Some(value) = value {
                style.numeric_locale = parse_bool(value, Some(param)).ok_or_else(|| bool_error(param, value))?;
                return Ok(false);
            }
            style.numeric_locale = !style.numeric_locale;
        }
        "null" => {
            if let Some(value) = value {
                style.null = value.to_string();
            }
        }
        "fieldsep" => {
            if let Some(value) = value {
                style.field_sep = Separator { text: value.to_string(), zero: false };
            }
        }
        "fieldsep_zero" => style.field_sep = Separator { text: String::new(), zero: true },
        "recordsep" => {
            if let Some(value) = value {
                style.record_sep = Separator { text: value.to_string(), zero: false };
            }
        }
        "recordsep_zero" => style.record_sep = Separator { text: String::new(), zero: true },
        "t" | "tuples_only" => {
            if let Some(value) = value {
                style.tuples_only = parse_bool(value, Some(param)).ok_or_else(|| bool_error(param, value))?;
                return Ok(false);
            }
            style.tuples_only = !style.tuples_only;
        }
        "C" | "title" => style.title = value.map(str::to_string),
        "T" | "tableattr" => style.table_attr = value.map(str::to_string),
        "pager" => {
            if let Some(value) = value {
                display.pager = if value.eq_ignore_ascii_case("always") {
                    PagerMode::Always
                } else {
                    match parse_bool(value, None) {
                        Some(true) => PagerMode::On,
                        Some(false) => PagerMode::Off,
                        None => return Err(enum_error(param, value, "on, off, always")),
                    }
                };
            } else {
                display.pager = if display.pager == PagerMode::On { PagerMode::Off } else { PagerMode::On };
            }
        }
        "pager_min_lines" => {
            if let Some(value) = value {
                style.pager_min_lines = parse_int(value).ok_or_else(|| format!("invalid value \"{value}\" for \"pager_min_lines\": integer expected"))?;
            }
        }
        "footer" => {
            if let Some(value) = value {
                style.footer = parse_bool(value, Some(param)).ok_or_else(|| bool_error(param, value))?;
                return Ok(false);
            }
            style.footer = !style.footer;
        }
        "columns" => {
            if let Some(value) = value {
                display.columns = atoi(value).max(0) as usize;
            }
        }
        other => return Err(format!("\\pset: unknown option: {other}")),
    }
    Ok(true)
}

/// psql `printPsetInfo`: the state of one option, as the line psql prints.
pub fn info(display: &Display, param: &str) -> String {
    let style = &display.style;
    let line = match param {
        "border" => format!("Border style is {}.", style.border),
        "columns" => {
            if display.columns == 0 {
                "Target width is unset.".to_string()
            } else {
                format!("Target width is {}.", display.columns)
            }
        }
        "x" | "expanded" | "vertical" => match style.expanded {
            Expanded::On => "Expanded display is on.".to_string(),
            Expanded::Auto => "Expanded display is used automatically.".to_string(),
            Expanded::Off => "Expanded display is off.".to_string(),
        },
        "xheader_width" => match style.xheader_width {
            XHeaderWidth::Full => "Expanded header width is \"full\".".to_string(),
            XHeaderWidth::Column => "Expanded header width is \"column\".".to_string(),
            XHeaderWidth::Page => "Expanded header width is \"page\".".to_string(),
            XHeaderWidth::Exact(n) => format!("Expanded header width is {n}."),
        },
        "csv_fieldsep" => format!("Field separator for CSV is \"{}\".", style.csv_field_sep as char),
        "fieldsep" => {
            if style.field_sep.zero {
                "Field separator is zero byte.".to_string()
            } else {
                format!("Field separator is \"{}\".", style.field_sep.text)
            }
        }
        "fieldsep_zero" => "Field separator is zero byte.".to_string(),
        "footer" => format!("Default footer is {}.", on_off(style.footer)),
        "format" => format!("Output format is {}.", crate::printer::format_name(style.format)),
        "linestyle" => format!("Line style is {}.", crate::printer::line_style_name(style.line_style)),
        "null" => format!("Null display is \"{}\".", style.null),
        "numericlocale" => format!("Locale-adjusted numeric output is {}.", on_off(style.numeric_locale)),
        "pager" => match display.pager {
            PagerMode::On => "Pager is used for long output.".to_string(),
            PagerMode::Always => "Pager is always used.".to_string(),
            PagerMode::Off => "Pager usage is off.".to_string(),
        },
        "pager_min_lines" => {
            let n = style.pager_min_lines;
            if n == 1 {
                format!("Pager won't be used for less than {n} line.")
            } else {
                format!("Pager won't be used for less than {n} lines.")
            }
        }
        "recordsep" => {
            if style.record_sep.zero {
                "Record separator is zero byte.".to_string()
            } else if style.record_sep.text == "\n" {
                "Record separator is <newline>.".to_string()
            } else {
                format!("Record separator is \"{}\".", style.record_sep.text)
            }
        }
        "recordsep_zero" => "Record separator is zero byte.".to_string(),
        "T" | "tableattr" => match &style.table_attr {
            Some(attr) => format!("Table attributes are \"{attr}\"."),
            None => "Table attributes unset.".to_string(),
        },
        "C" | "title" => match &style.title {
            Some(title) => format!("Title is \"{title}\"."),
            None => "Title is unset.".to_string(),
        },
        "t" | "tuples_only" => format!("Tuples only is {}.", on_off(style.tuples_only)),
        "unicode_border_linestyle" => format!("Unicode border line style is \"{}\".", unicode_name(style.unicode_border)),
        "unicode_column_linestyle" => format!("Unicode column line style is \"{}\".", unicode_name(style.unicode_column)),
        "unicode_header_linestyle" => format!("Unicode header line style is \"{}\".", unicode_name(style.unicode_header)),
        _ => return String::new(),
    };
    format!("{line}\n")
}

/// psql `pset_value_string`: the value of one option, quoted the way `\pset` reads it back.
pub fn value_string(display: &Display, param: &str) -> String {
    let style = &display.style;
    match param {
        "border" => style.border.to_string(),
        "columns" => display.columns.to_string(),
        "csv_fieldsep" => quoted(&(style.csv_field_sep as char).to_string()),
        "expanded" => match style.expanded {
            Expanded::Auto => "auto".to_string(),
            Expanded::On => "on".to_string(),
            Expanded::Off => "off".to_string(),
        },
        "fieldsep" => quoted(&style.field_sep.text),
        "fieldsep_zero" => on_off(style.field_sep.zero).to_string(),
        "footer" => on_off(style.footer).to_string(),
        "format" => crate::printer::format_name(style.format).to_string(),
        "linestyle" => crate::printer::line_style_name(style.line_style).to_string(),
        "null" => quoted(&style.null),
        "numericlocale" => on_off(style.numeric_locale).to_string(),
        "pager" => match display.pager {
            PagerMode::Off => "0",
            PagerMode::On => "1",
            PagerMode::Always => "2",
        }
        .to_string(),
        "pager_min_lines" => style.pager_min_lines.to_string(),
        "recordsep" => quoted(&style.record_sep.text),
        "recordsep_zero" => on_off(style.record_sep.zero).to_string(),
        "tableattr" => style.table_attr.as_deref().map(quoted).unwrap_or_default(),
        "title" => style.title.as_deref().map(quoted).unwrap_or_default(),
        "tuples_only" => on_off(style.tuples_only).to_string(),
        "unicode_border_linestyle" => unicode_name(style.unicode_border).to_string(),
        "unicode_column_linestyle" => unicode_name(style.unicode_column).to_string(),
        "unicode_header_linestyle" => unicode_name(style.unicode_header).to_string(),
        "xheader_width" => match style.xheader_width {
            XHeaderWidth::Full => "full".to_string(),
            XHeaderWidth::Column => "column".to_string(),
            XHeaderWidth::Page => "page".to_string(),
            XHeaderWidth::Exact(n) => n.to_string(),
        },
        _ => "ERROR".to_string(),
    }
}

/// psql `set_unicode_line_style`'s name for a rule.
fn unicode_name(rule: UniRule) -> &'static str {
    match rule {
        UniRule::Single => "single",
        UniRule::Double => "double",
    }
}

/// psql `pset_quoted_string`: single quotes, a newline written as `\n`, a quote as `\'`.
fn quoted(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\'' => out.push_str("\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// `\pset format NAME`: psql matches a prefix of the name, `latex-longtable` as a whole.
fn parse_format(value: &str) -> Result<Format, String> {
    const NAMES: [(&str, Format); 8] = [
        ("aligned", Format::Aligned),
        ("asciidoc", Format::Asciidoc),
        ("csv", Format::Csv),
        ("html", Format::Html),
        ("latex", Format::Latex),
        ("troff-ms", Format::TroffMs),
        ("unaligned", Format::Unaligned),
        ("wrapped", Format::Wrapped),
    ];
    let len = value.len();
    let mut found: Option<usize> = None;
    for (i, (name, _)) in NAMES.iter().enumerate() {
        if name.len() >= len && name[..len].eq_ignore_ascii_case(value) {
            match found {
                None => found = Some(i),
                Some(first) => {
                    return Err(format!(
                        "\\pset: ambiguous abbreviation \"{value}\" matches both \"{}\" and \"{}\"",
                        NAMES[first].0, name
                    ))
                }
            }
        }
    }
    if let Some(i) = found {
        return Ok(NAMES[i].1);
    }
    if "latex-longtable".len() >= len && "latex-longtable"[..len].eq_ignore_ascii_case(value) {
        return Ok(Format::LatexLongtable);
    }
    Err("\\pset: allowed formats are aligned, asciidoc, csv, html, latex, latex-longtable, troff-ms, unaligned, wrapped".to_string())
}

/// Index of the first of `names` that `value` abbreviates (psql `pg_strncasecmp(name, value, len)`).
fn prefix_of(value: &str, names: &[&str]) -> Option<usize> {
    let len = value.len();
    if len == 0 {
        return None;
    }
    names.iter().position(|name| name.len() >= len && name[..len].eq_ignore_ascii_case(value))
}

/// psql `ParseVariableBool`: true, false, yes, no, on, off, 1, 0 (prefixes of the words count).
pub fn parse_bool(value: &str, _name: Option<&str>) -> Option<bool> {
    let len = value.len();
    let word = |w: &str| len > 0 && w.len() >= len && w[..len].eq_ignore_ascii_case(value);
    if word("true") || word("yes") {
        return Some(true);
    }
    if word("false") || word("no") {
        return Some(false);
    }
    if value.eq_ignore_ascii_case("on") {
        return Some(true);
    }
    if value.eq_ignore_ascii_case("of") || value.eq_ignore_ascii_case("off") {
        return Some(false);
    }
    match value {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// psql `bool_substitute_hook` (startup.c): an empty value of ON_ERROR_STOP, as in `\set ON_ERROR_STOP` or
/// `-v ON_ERROR_STOP=`, is `on` before the hook parses it, and the variable holds `on`.
pub fn bool_substitute(name: &str, value: String) -> String {
    if name == "ON_ERROR_STOP" && value.is_empty() { "on".to_owned() } else { value }
}

fn bool_error(param: &str, value: &str) -> String {
    format!("unrecognized value \"{value}\" for \"{param}\": Boolean expected")
}

fn enum_error(param: &str, value: &str, allowed: &str) -> String {
    format!("unrecognized value \"{value}\" for \"{param}\"\nAvailable values are: {allowed}.")
}

/// C `atoi`: leading blanks, an optional sign and digits; 0 when there are none.
fn atoi(value: &str) -> i32 {
    let trimmed = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (sign, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (-1i64, &trimmed[1..]),
        Some(b'+') => (1i64, &trimmed[1..]),
        _ => (1i64, trimmed),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    let number = digits.parse::<i64>().unwrap_or(0);
    (sign * number) as i32
}

/// psql `ParseVariableNum` (`strtol` base 0): the whole value must be an integer.
fn parse_int(value: &str) -> Option<i32> {
    let (negative, rest) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let (radix, digits) = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        (16, hex)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let number = i64::from_str_radix(digits, radix).ok()?;
    let number = if negative { -number } else { number };
    i32::try_from(number).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_on_error_stop_is_on_as_psql_substitutes_it() {
        // psql: `\set ON_ERROR_STOP ''` and `-v ON_ERROR_STOP=` stop on the first error (exit 3).
        assert_eq!(bool_substitute("ON_ERROR_STOP", String::new()), "on");
        assert_eq!(parse_bool(&bool_substitute("ON_ERROR_STOP", String::new()), None), Some(true));
        assert_eq!(bool_substitute("ON_ERROR_STOP", "x".into()), "x");
    }
}
