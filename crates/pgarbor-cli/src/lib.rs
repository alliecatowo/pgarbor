//! The `pgarbor` command-line tool as a library (so integration tests can call it in-process).
//! `main.rs` is a thin wrapper around [`run_from_env`].
//!
//! CONTRACT: the grammar (`cli`), exit codes (`exit`), JSON schemas (`reports`) and the
//! `// CONTRACT` items elsewhere are frozen at `contracts-v1`; see `contracts/crates/pgarbor-cli.md`.
//!
//! ## Layout
//! | area | modules |
//! |---|---|
//! | frozen interface | [`cli`], [`exit`], [`ctx`], [`reports`], [`signals`], [`confirm`], [`dispatch`] |
//! | helpers | [`paths`], [`open`], [`table`], [`render`], [`humanize`], [`sql_script`], [`transcript_file`] |
//! | serving | [`serve_registry`], [`control`], [`control_client`] |
//! | commands | [`cmd`] (init, serve, shell, exec, status, inspect, verify, compact, doctor, version, dump, import, branch/*) |
//!
//! ## Entry points
//! * [`run_from_env`]: parse `std::env::args_os`, run, return the process `ExitCode`.
//! * [`run_with`]: same with explicit args and sinks (tests).
//! Clap usage errors exit 64 (not clap's default 2: exit 2 is reserved for "address in use" by
//! harness-02); `--help`/`--version` exit 0 and print to stdout.
#![allow(dead_code)]

pub mod branch_ops;
pub mod cli;
pub mod cmd;
pub mod config;
pub mod config_file;
pub mod confirm;
pub mod control;
pub mod control_client;
pub mod copy_io;
pub mod ctx;
pub mod dispatch;
pub mod display;
pub mod exit;
pub mod hba;
pub mod next_steps;
pub mod humanize;
pub mod line_edit;
pub mod meta;
pub mod open;
pub mod paths;
pub mod pset;
pub mod printer;
pub mod render;
pub mod reports;
pub mod pid_file;
pub mod serve_registry;
pub mod signals;
pub mod style;
pub mod sql_script;
pub mod suggest;
pub mod table;
pub mod transcript_file;

use std::ffi::OsString;

use clap::{CommandFactory, FromArgMatches};

use crate::cli::Cli;
use crate::ctx::Ctx;
use crate::exit::Exit;

/// Parse and run with explicit arguments (`args[0]` is the program name) and output sinks.
/// Returns the exit status instead of terminating the process.
pub fn run_with<I, T>(args: I, ctx_factory: impl FnOnce(&Cli) -> Ctx) -> Exit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let command = Cli::command().color(style::clap_choice(style::when_from_args(&args))).styles(style::help_styles());
    let cli = match command.try_get_matches_from(args.clone()).and_then(|m| {
        let mut cli = Cli::from_arg_matches(&m)?;
        // `-c` and `-f` are separate flags; their order on the line is read from the matches.
        if let cli::Command::Shell(shell) = &mut cli.command {
            shell.sources = cmd::shell_options::sources_in_order(&m);
        }
        Ok(cli)
    }) {
        Ok(c) => c,
        Err(e) => {
            use clap::error::ErrorKind;
            // Bare `pgarbor` on a terminal: the first-run guide instead of clap's usage text. Pipes
            // and files keep the usage text (the same bytes as before).
            if args.len() == 1 && e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand && crate::suggest::extras_on(crate::line_edit::terminal_supports_editing()) {
                let folder = std::env::current_dir().map(|dir| next_steps::databases_in(&dir)).unwrap_or_default();
                let mut out = std::io::stdout();
                for line in next_steps::first_run_lines(&folder) {
                    let _ = std::io::Write::write_all(&mut out, format!("{line}\n").as_bytes());
                }
                return Exit::OK;
            }
            let code = match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => 0,
                _ => Exit::USAGE.code(),
            };
            let _ = e.print();
            return Exit(code);
        }
    };
    let mut ctx = ctx_factory(&cli);
    match dispatch::dispatch(&mut ctx, &cli) {
        Ok(exit) => exit,
        Err(err) => {
            err.render(&mut ctx);
            err.exit
        }
    }
}

/// Real process entry (see `main.rs`).
pub fn run_from_env() -> std::process::ExitCode {
    let exit = run_with(std::env::args_os(), |cli| Ctx::stdio(cli.json, cli.quiet, cli.verbose, cli.color));
    exit.into()
}
