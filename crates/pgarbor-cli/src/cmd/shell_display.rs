//! Display commands of the shell: `\pset`, `\x`, `\a`, `\t` and `\timing` (psql `command.c`, `do_pset`).
//! They only change [`ShellSettings`]; the output is produced by [`crate::render::print_result_with`].
//!
//! Messages follow psql: a setting prints what it is now (`Border style is 2.`), `\x`, `\a`, `\t`
//! and `\timing` print their state, and `\pset NAME` without a value prints the current state.
//! Options psql has that PGArbor does not implement yet are refused by name, not ignored.

use crate::cli::FormatArg;
use crate::cmd::shell_meta::{parse_bool, ShellSettings};
use crate::ctx::Ctx;
use crate::display::{expanded_message, PagerMode};
use crate::table::Expanded;

/// Run one display command. `command` is the backslash name without the slash; `arg` is the rest.
pub fn run(ctx: &mut Ctx, settings: &mut ShellSettings, command: &str, arg: &str) {
    let outcome = match command {
        "timing" => toggle(arg, settings.timing, "timing").map(|on| {
            settings.timing = on;
            timing_message(on)
        }),
        "x" => expanded_command(arg, settings.display.style.expanded).map(|mode| {
            settings.display.style.expanded = mode;
            expanded_message(mode).to_string()
        }),
        "t" => toggle(arg, settings.display.style.tuples_only, "t").map(|on| {
            settings.display.style.tuples_only = on;
            tuples_message(on)
        }),
        "a" if arg.is_empty() => {
            let name = if format_name(settings) == "aligned" { "unaligned" } else { "aligned" };
            set_format(settings, name)
        }
        "a" => Err(format!("\\a: takes no argument, got \"{arg}\"")),
        "csv" => {
            let name = if format_name(settings) == "csv" { "aligned" } else { "csv" };
            set_format(settings, name)
        }
        "pset" => pset(settings, arg),
        _ => Ok(String::new()),
    };
    match outcome {
        // psql -q: the settings report nothing; errors are still printed.
        Ok(message) if message.is_empty() || settings.quiet => {}
        Ok(message) => ctx.out_line(&message),
        Err(message) => crate::cmd::shell_meta::write_diagnostic(ctx, &message),
    }
}

/// `\pset NAME [VALUE]`: set (and report) one option, or report it when no value is given.
pub fn pset(settings: &mut ShellSettings, arg: &str) -> Result<String, String> {
    let (param, raw) = match arg.split_once(char::is_whitespace) {
        Some((param, value)) => (param, value.trim()),
        None => (arg, ""),
    };
    let value = unquote(raw);
    let has_value = !raw.is_empty();
    if param == "format" {
        return if has_value { set_format(settings, value) } else { Ok(format_message(settings)) };
    }
    let style = &mut settings.display.style;
    match param {
        "" => Err("\\pset: missing required argument".to_string()),
        "border" if has_value => {
            style.border = match value {
                "0" => 0,
                "1" => 1,
                "2" => 2,
                _ => return Err("\\pset: border must be 0, 1 or 2".to_string()),
            };
            Ok(format!("Border style is {}.", style.border))
        }
        "border" => Ok(format!("Border style is {}.", style.border)),
        "null" if has_value => {
            style.null = value.to_string();
            Ok(format!("Null display is \"{}\".", style.null))
        }
        "null" => Ok(format!("Null display is \"{}\".", style.null)),
        "fieldsep" if has_value => {
            style.field_sep = value.to_string();
            Ok(format!("Field separator is \"{}\".", style.field_sep))
        }
        "fieldsep" => Ok(format!("Field separator is \"{}\".", style.field_sep)),
        "footer" => {
            style.footer = toggle(raw, style.footer, "pset footer")?;
            // psql says nothing about the footer.
            Ok(String::new())
        }
        "tuples_only" | "t" => {
            style.tuples_only = toggle(raw, style.tuples_only, "pset tuples_only")?;
            Ok(tuples_message(style.tuples_only))
        }
        "expanded" | "x" => {
            style.expanded = expanded_command(value, style.expanded)?;
            Ok(expanded_message(style.expanded).to_string())
        }
        "pager" if has_value => {
            settings.display.pager = match value {
                "on" => PagerMode::On,
                "off" => PagerMode::Off,
                "always" => PagerMode::Always,
                _ => return Err("\\pset: pager must be on, off or always".to_string()),
            };
            Ok(pager_message(settings.display.pager))
        }
        "pager" => Ok(pager_message(settings.display.pager)),
        "columns" if has_value => {
            settings.display.columns = value.parse::<usize>().map_err(|_| "\\pset: columns must be a non-negative number".to_string())?;
            Ok(columns_message(settings.display.columns))
        }
        "columns" => Ok(columns_message(settings.display.columns)),
        "linestyle" | "unicode_border_linestyle" | "unicode_column_linestyle" | "unicode_header_linestyle" | "csv_fieldsep"
        | "recordsep" | "recordsep_zero" | "fieldsep_zero" | "numericlocale" | "title" | "C" | "tableattr" | "T"
        | "pager_min_lines" | "vertical" | "xheader_width" => {
            Err(format!("\\pset: option \"{param}\" is not supported by PGArbor yet"))
        }
        other => Err(format!("\\pset: unknown option: {other}")),
    }
}

/// `\x [on|off|auto]`: with no argument the state toggles (psql: auto turns off).
fn expanded_command(arg: &str, current: Expanded) -> Result<Expanded, String> {
    match arg.to_ascii_lowercase().as_str() {
        "" => Ok(if current == Expanded::Off { Expanded::On } else { Expanded::Off }),
        "auto" => Ok(Expanded::Auto),
        other => match parse_bool(other) {
            Some(true) => Ok(Expanded::On),
            Some(false) => Ok(Expanded::Off),
            None => Err(format!("\\x: unrecognized value \"{arg}\" (use on, off or auto)")),
        },
    }
}

/// `on`/`off` (psql spellings) or, with no argument, the opposite of `current`.
fn toggle(arg: &str, current: bool, name: &str) -> Result<bool, String> {
    if arg.is_empty() {
        return Ok(!current);
    }
    parse_bool(arg).ok_or_else(|| format!("\\{name}: unrecognized value \"{arg}\" (use on or off)"))
}

/// Remove one pair of matching quotes (`\pset null '~'`).
fn unquote(value: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(inner) = value.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)) {
            return inner;
        }
    }
    value
}

fn timing_message(on: bool) -> String {
    if on { "Timing is on." } else { "Timing is off." }.to_string()
}

fn tuples_message(on: bool) -> String {
    if on { "Tuples only is on." } else { "Tuples only is off." }.to_string()
}

/// The `\pset format` names; `csv` and `json` replace the table renderer, the others style it.
fn set_format(settings: &mut ShellSettings, name: &str) -> Result<String, String> {
    let (format, unaligned, wrapped) = match name {
        "aligned" => (FormatArg::Table, false, false),
        "unaligned" => (FormatArg::Table, true, false),
        "wrapped" => (FormatArg::Table, false, true),
        "csv" => (FormatArg::Csv, false, false),
        "json" => (FormatArg::Json, false, false),
        _ => return Err("\\pset: allowed formats are aligned, asciidoc, csv, html, latex, latex-longtable, troff-ms, unaligned, wrapped".to_string()),
    };
    settings.format = Some(format);
    settings.display.style.psql_csv = name == "csv";
    (settings.display.style.unaligned, settings.display.style.wrapped) = (unaligned, wrapped);
    Ok(format_message(settings))
}

fn format_name(settings: &ShellSettings) -> &'static str {
    let style = &settings.display.style;
    match settings.format {
        Some(FormatArg::Csv) => "csv",
        Some(FormatArg::Json) => "json",
        _ if style.unaligned => "unaligned",
        _ if style.wrapped => "wrapped",
        _ => "aligned",
    }
}

fn format_message(settings: &ShellSettings) -> String {
    format!("Output format is {}.", format_name(settings))
}

fn pager_message(mode: PagerMode) -> String {
    match mode {
        PagerMode::On => "Pager is used for long output.",
        PagerMode::Always => "Pager is always used.",
        PagerMode::Off => "Pager usage is off.",
    }
    .to_string()
}

fn columns_message(columns: usize) -> String {
    if columns == 0 { "Target width is unset.".to_string() } else { format!("Target width is {columns}.") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_accept_psql_spellings_and_reject_others() {
        assert_eq!(toggle("", false, "t"), Ok(true));
        assert_eq!(toggle("OFF", true, "t"), Ok(false));
        assert!(toggle("maybe", true, "t").is_err());
    }

    #[test]
    fn expanded_toggle_turns_auto_off_like_psql() {
        assert_eq!(expanded_command("", Expanded::Off), Ok(Expanded::On));
        assert_eq!(expanded_command("", Expanded::Auto), Ok(Expanded::Off));
        assert_eq!(expanded_command("auto", Expanded::Off), Ok(Expanded::Auto));
    }

    #[test]
    fn pset_sets_border_null_and_format() {
        let mut settings = ShellSettings::default();
        assert_eq!(pset(&mut settings, "border 2"), Ok("Border style is 2.".to_string()));
        assert_eq!(settings.display.style.border, 2);
        assert!(pset(&mut settings, "border 7").is_err());
        assert_eq!(pset(&mut settings, "null '~'"), Ok("Null display is \"~\".".to_string()));
        assert_eq!(settings.display.style.null, "~");
        assert_eq!(pset(&mut settings, "format unaligned"), Ok("Output format is unaligned.".to_string()));
        assert!(settings.display.style.unaligned);
    }

    #[test]
    fn pset_reports_unsupported_and_unknown_options_by_name() {
        let mut settings = ShellSettings::default();
        assert!(pset(&mut settings, "linestyle ascii").unwrap_err().contains("not supported"));
        assert_eq!(pset(&mut settings, "bogus"), Err("\\pset: unknown option: bogus".to_string()));
        assert_eq!(pset(&mut settings, ""), Err("\\pset: missing required argument".to_string()));
    }

    #[test]
    fn pset_pager_and_columns() {
        let mut settings = ShellSettings::default();
        assert_eq!(settings.display.pager, PagerMode::On);
        assert_eq!(pset(&mut settings, "pager always"), Ok("Pager is always used.".to_string()));
        assert_eq!(pset(&mut settings, "columns 80"), Ok("Target width is 80.".to_string()));
        assert_eq!(settings.display.columns, 80);
    }
}
