//! The psql command-line options of `pgarbor shell`: the order of its `-c` and `-f` actions, and the
//! settings that the other flags (`-v`, `-P`, `-A`, `-t`, `-x`, `-F`, `-q`, `-e`, ...) start a run with.

use std::path::PathBuf;

use clap::ArgMatches;

use crate::cli::{ShellArgs, ShellSource};
use crate::cmd::shell_display;
use crate::cmd::shell_meta::ShellSettings;
use crate::ctx::{CliError, CliResult};
use crate::table::Separator;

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
/// output flags as the `\pset` they stand for (without messages), then `-P`, then `-F`/`-z`,
/// then `-R`/`-0`, then `-v`.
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
    let mut settings = ShellSettings {
        quiet,
        echo_queries,
        echo_hidden: args.echo_hidden,
        echo_all,
        echo_errors,
        single_step: args.single_step,
        single_line: args.single_line,
        ..crate::cmd::shell::startup_settings()
    };
    let mut apply = |text: &str| shell_display::pset(&mut settings, text).map(drop).map_err(CliError::usage);
    if args.no_align { apply("format unaligned")?; }
    if args.csv { apply("format csv")?; }
    if args.html { apply("format html")?; }
    if args.tuples_only { apply("tuples_only on")?; }
    if args.expanded { apply("expanded on")?; }
    for option in &args.pset {
        match option.split_once('=') {
            Some((name, value)) => apply(&format!("{} {}", name.trim(), value))?,
            None => apply(option.trim())?,
        }
    }
    if let Some(separator) = &args.field_separator {
        settings.display.style.field_sep = Separator { text: separator.clone(), zero: false };
    }
    if args.field_separator_zero {
        settings.display.style.field_sep = Separator { text: String::new(), zero: true };
    }
    if let Some(separator) = &args.record_separator {
        settings.display.style.record_sep = Separator { text: separator.clone(), zero: false };
    }
    if args.record_separator_zero {
        settings.display.style.record_sep = Separator { text: String::new(), zero: true };
    }
    if let Some(attr) = &args.table_attr {
        settings.display.style.table_attr = Some(attr.clone());
    }
    for item in &args.variables {
        // `-v NAME` without a value unsets the variable, as psql does.
        match item.split_once('=') {
            Some((name, value)) => settings.variables.insert(name.to_string(), crate::pset::bool_substitute(name, value.to_string())),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn shell_flags_keep_the_order_of_sources_and_set_the_run_settings() {
        let argv = ["pgarbor", "shell", "--set", "A=1", "-A", "-c", "select 1", "-f", "x.sql", "-c", "select 2"];
        let matches = Cli::command().try_get_matches_from(argv).expect("the flags parse");
        let order = sources_in_order(&matches);
        assert_eq!(order.len(), 3);
        assert!(matches!(&order[0], ShellSource::Command(sql) if sql == "select 1"));
        assert!(matches!(&order[1], ShellSource::File(path) if path == std::path::Path::new("x.sql")));
        assert!(matches!(&order[2], ShellSource::Command(sql) if sql == "select 2"));
        let cli = Cli::from_arg_matches(&matches).expect("the matches convert");
        if let Command::Shell(args) = &cli.command {
            let settings = settings_for(args, false).expect("the settings are valid");
            assert_eq!(settings.display.style.format, crate::table::Format::Unaligned);
            assert_eq!(settings.variables.get("A").map(String::as_str), Some("1"));
        } else {
            unreachable!("the argv names the shell command");
        }
    }
}

#[cfg(test)]
#[path = "shell_options_wave71_tests.rs"]
mod wave71_tests;
