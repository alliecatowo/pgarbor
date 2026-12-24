//! Display commands of the shell: `\pset`, `\x`, `\a`, `\t`, `\timing` and `\csv` (psql `command.c`).
//! They only change [`ShellSettings`]; the output is produced by [`crate::render::print_result_with`].
//!
//! Messages follow psql: a setting prints what it is now (`Border style is 2.`), `\x`, `\a`, `\t`
//! and `\timing` print their state, and `\pset NAME` without a value prints the current state.
//! The `\pset` options and their messages live in [`crate::pset`].

use crate::cmd::shell_meta::{parse_bool, ShellSettings};
use crate::ctx::Ctx;
use crate::display::expanded_message;
use crate::table::{Expanded, Format};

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
            let format = if settings.display.style.format == Format::Unaligned { Format::Aligned } else { Format::Unaligned };
            set_format(settings, format)
        }
        "a" => Err(format!("\\a: takes no argument, got \"{arg}\"")),
        "csv" => {
            let format = if settings.display.style.format == Format::Csv { Format::Aligned } else { Format::Csv };
            set_format(settings, format)
        }
        "pset" => pset(settings, arg),
        _ => Ok(String::new()),
    };
    match outcome {
        // psql -q: the settings report nothing; errors are still printed.
        Ok(message) if message.is_empty() || settings.quiet => {}
        Ok(message) => {
            for line in message.lines() {
                ctx.out_line(line);
            }
        }
        Err(message) => crate::cmd::shell_meta::write_diagnostic(ctx, &message),
    }
}

/// `\pset NAME [VALUE]`: psql's `exec_command_pset`. With no name it lists every option.
pub fn pset(settings: &mut ShellSettings, arg: &str) -> Result<String, String> {
    let arg = arg.trim();
    let (param, rest) = match arg.split_once(char::is_whitespace) {
        Some((param, rest)) => (param, rest.trim()),
        None => (arg, ""),
    };
    let value = if rest.is_empty() { None } else { Some(unquote(rest)) };
    crate::pset::run(&mut settings.display, param, value)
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

/// `\a` and `\csv`: set the table format and print its name, as psql's `\a` does.
fn set_format(settings: &mut ShellSettings, format: Format) -> Result<String, String> {
    settings.display.style.format = format;
    Ok(format!("Output format is {}.", crate::printer::format_name(format)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::shell_meta::ShellSettings;
    use crate::display::PagerMode;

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
        assert_eq!(pset(&mut settings, "border 2"), Ok("Border style is 2.\n".to_string()));
        assert_eq!(settings.display.style.border, 2);
        assert_eq!(pset(&mut settings, "border 7"), Ok("Border style is 7.\n".to_string()));
        assert_eq!(pset(&mut settings, "null '~'"), Ok("Null display is \"~\".\n".to_string()));
        assert_eq!(settings.display.style.null, "~");
        assert_eq!(pset(&mut settings, "format unaligned"), Ok("Output format is unaligned.\n".to_string()));
        assert_eq!(settings.display.style.format, Format::Unaligned);
    }

    #[test]
    fn pset_reports_unknown_options_by_name() {
        let mut settings = ShellSettings::default();
        assert_eq!(pset(&mut settings, "bogus"), Err("\\pset: unknown option: bogus".to_string()));
        let listing = pset(&mut settings, "").expect("listing");
        assert!(listing.starts_with("border                   1\n"));
    }

    #[test]
    fn pset_pager_and_columns() {
        let mut settings = ShellSettings::default();
        assert_eq!(settings.display.pager, PagerMode::On);
        assert_eq!(pset(&mut settings, "pager always"), Ok("Pager is always used.\n".to_string()));
        assert_eq!(pset(&mut settings, "columns 80"), Ok("Target width is 80.\n".to_string()));
        assert_eq!(settings.display.columns, 80);
    }
}
