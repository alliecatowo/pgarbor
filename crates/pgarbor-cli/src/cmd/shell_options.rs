//! The psql command-line options of `pgarbor shell`: the order of its `-c` and `-f` actions, and the
//! settings that the other flags (`-v`, `-P`, `-A`, `-t`, `-x`, `-F`, `-q`, `-e`, ...) start a run with.

use std::path::PathBuf;

use clap::ArgMatches;
use pgarbor::PgError;

use crate::cli::{ShellArgs, ShellSource};
use crate::cmd::shell_display;
use crate::cmd::shell_meta::ShellSettings;
use crate::ctx::{CliError, CliResult};

/// The `-c` and `-f` actions of the `shell` command, in the order they were typed. clap keeps
/// each flag in its own list, so the position of every value is read from the matches.
pub fn sources_in_order(matches: &ArgMatches) -> Vec<ShellSource> {
    let Some(shell) = matches.subcommand_matches("shell") else { return Vec::new() };
    let mut found: Vec<(usize, ShellSource)> = Vec::new();
    if let (Some(at), Some(values)) = (shell.indices_of("command"), shell.get_many::<String>("command")) {
        found.extend(at.zip(values).map(|(index, sql)| (index, ShellSource::Command(sql.clone()))));
    }
    if let (Some(at), Some(values)) = (shell.indices_of("script"), shell.get_many::<std::path::PathBuf>("script")) {
        found.extend(at.zip(values).map(|(index, path)| (index, ShellSource::File(path.clone()))));
    }
    found.sort_by_key(|(index, _)| *index);
    found.into_iter().map(|(_, source)| source).collect()
}

/// The settings a run starts with. The flags are applied as psql applies them at startup: the
/// output flags as the `\pset` they stand for (without messages), then `-P`, then `-v`.
pub fn settings_for(args: &ShellArgs, quiet: bool) -> CliResult<ShellSettings> {
    // psql keeps one echo mode, and the last of -a, -b and -e given wins. The flags do not keep
    // their order, so here -a beats -b and -b beats -e.
    let (echo_all, echo_errors, echo_queries) = if args.echo_all {
        (true, false, false)
    } else if args.echo_errors {
        (false, true, false)
    } else {
        (false, false, args.echo_queries)
    };
    let mut settings = ShellSettings { quiet, echo_queries, echo_all, echo_errors, single_step: args.single_step, ..ShellSettings::default() };
    if args.html {
        return Err(CliError::from(PgError::unimplemented("CLI-29", "-H (HTML output) is not supported by PGArbor yet")));
    }
    let mut apply = |text: &str| shell_display::pset(&mut settings, text).map(drop).map_err(CliError::usage);
    if args.no_align { apply("format unaligned")?; }
    if args.csv { apply("format csv")?; }
    if args.tuples_only { apply("tuples_only on")?; }
    if args.expanded { apply("expanded on")?; }
    for option in &args.pset {
        match option.split_once('=') {
            Some((name, value)) => apply(&format!("{} {}", name.trim(), value))?,
            None => apply(option.trim())?,
        }
    }
    if let Some(separator) = &args.field_separator {
        settings.display.style.field_sep = separator.clone();
    }
    if args.field_separator_zero {
        settings.display.style.field_sep = "\0".to_string();
    }
    for item in &args.variables {
        // `-v NAME` without a value unsets the variable, as psql does.
        match item.split_once('=') {
            Some((name, value)) => settings.variables.insert(name.to_string(), value.to_string()),
            None => settings.variables.remove(item.as_str()),
        };
    }
    Ok(settings)
}

/// The startup file of psql: `$PSQLRC` when it is set and not empty, else `~/.psqlrc`.
pub fn psqlrc_path() -> Option<PathBuf> {
    match std::env::var_os("PSQLRC") {
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => std::env::var_os("HOME").filter(|home| !home.is_empty()).map(|home| PathBuf::from(home).join(".psqlrc")),
    }
}
