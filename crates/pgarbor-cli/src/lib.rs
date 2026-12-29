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
//!
//! Clap usage errors exit 64 (not clap's default 2: exit 2 is reserved for "address in use" by
//! harness-02); `--help`/`--version` exit 0 and print to stdout.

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
mod serve_runtime;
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

#[cfg(not(target_arch = "wasm32"))]
fn argv0_basename(arg0: &std::ffi::OsStr) -> Option<String> {
    std::path::Path::new(arg0)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

#[cfg(not(target_arch = "wasm32"))]
fn utf8_args(args: &[OsString]) -> Result<Vec<String>, crate::ctx::CliError> {
    args.iter()
        .map(|a| {
            a.to_str().map(str::to_string).ok_or_else(|| {
                crate::ctx::CliError::usage(format!("argument is not valid UTF-8: {}", a.to_string_lossy()))
            })
        })
        .collect()
}

/// Parse and run with explicit arguments (`args[0]` is the program name) and output sinks.
/// Returns the exit status instead of terminating the process.
pub fn run_with<I, T>(args: I, ctx_factory: impl FnOnce(&Cli) -> Ctx) -> Exit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(name) = args.first().and_then(|a| argv0_basename(a.as_os_str())) {
        let dropin = match name.as_str() {
            "initdb" => Some(cmd::initdb::run_initdb as fn(&[String]) -> crate::ctx::CliResult<Exit>),
            "postgres" | "postmaster" => Some(cmd::postgres_front::run_postgres as fn(&[String]) -> crate::ctx::CliResult<Exit>),
            _ => None,
        };
        if let Some(entry) = dropin {
            let result = utf8_args(&args[1..]).and_then(|rest| entry(&rest));
            return match result {
                Ok(exit) => exit,
                Err(err) => {
                    let mut err_ctx = Ctx::stdio(false, false, 0, style::ColorWhen::Auto);
                    err.render(&mut err_ctx);
                    err.exit
                }
            };
        }
    }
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
    let key = match open::load_encryption_key(cli.key_env.as_deref(), cli.key_file.as_deref()) {
        Ok(k) => k,
        Err(err) => {
            err.render(&mut ctx);
            return err.exit;
        }
    };
    let _key_guard = open::enter_encryption_key(key);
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

#[cfg(test)]
mod wave5_tests {
    use super::*;
    use clap::Parser;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Buf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
        }
    }

    impl std::io::Write for Buf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run_cli(args: &[&str]) -> (Exit, String, String) {
        let out = Buf::default();
        let err = Buf::default();
        let out_c = out.clone();
        let err_c = err.clone();
        let exit = run_with(args.iter().copied(), |cli| {
            Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
        });
        (exit, out.text(), err.text())
    }

    #[test]
    fn argv0_dispatches_initdb_and_postgres_and_postmaster() {
        let (e1, _, _) = run_cli(&["/usr/local/bin/initdb", "--version"]);
        assert_eq!(e1, Exit::OK);
        let (e2, _, _) = run_cli(&["/usr/local/bin/postgres", "--version"]);
        assert_eq!(e2, Exit::OK);
        let (e3, _, _) = run_cli(&["postmaster", "--version"]);
        assert_eq!(e3, Exit::OK);
        let (e4, out, _) = run_cli(&["pgarbor", "--json", "version"]);
        assert_eq!(e4, Exit::OK);
        assert!(out.contains("pgarbor"));
    }

    #[cfg(unix)]
    #[test]
    fn argv0_dropin_rejects_non_utf8_arg() {
        use std::os::unix::ffi::OsStringExt;
        let args = vec![OsString::from("initdb"), OsString::from_vec(vec![0xff, 0xfe])];
        let exit = run_with(args, |cli| Ctx::stdio(cli.json, cli.quiet, cli.verbose, cli.color));
        assert_eq!(exit, Exit::USAGE);
    }

    #[test]
    fn history_protect_unprotect_sweep_and_reset_unprotected_main() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("app.pga");
        let db_s = db.to_str().expect("utf8");

        let (e, _, err) = run_cli(&["pgarbor", "init", db_s]);
        assert_eq!(e, Exit::OK, "{err}");

        let (e, _, err) = run_cli(&["pgarbor", "branch", "snapshot", "create", "main", "s1", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");

        // Main is not explicitly protected yet: reset --to-snapshot --yes must pass.
        let (e, out, err) = run_cli(&["pgarbor", "branch", "reset", "main", "--to-snapshot", "s1", "--yes", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        assert!(out.contains("reset branch \"main\""), "{out}");

        // Explicitly protecting main blocks reset until unprotected.
        let (e, out, err) = run_cli(&["pgarbor", "branch", "protect", "main", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        assert!(out.contains("protected"), "{out}");

        let (e, _, err) = run_cli(&["pgarbor", "branch", "reset", "main", "--to-snapshot", "s1", "--yes", "--db", db_s]);
        assert_eq!(e, Exit::REFUSED, "{err}");
        assert!(err.contains("cannot reset protected branch"), "{err}");

        let (e, out, err) = run_cli(&["pgarbor", "branch", "unprotect", "main", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        assert!(out.contains("unprotected"), "{out}");

        let (e, _, err) = run_cli(&["pgarbor", "branch", "reset", "main", "--to-snapshot", "s1", "--yes", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");

        let (e, out, err) = run_cli(&["pgarbor", "--json", "history", "main", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let hist: serde_json::Value = serde_json::from_str(&out).expect("history json");
        assert_eq!(hist["branch"], "main");
        assert!(hist["entries"].as_array().is_some_and(|a| !a.is_empty()), "{out}");

        let (e, out, err) = run_cli(&["pgarbor", "--json", "branch", "sweep", "--db", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let swept: serde_json::Value = serde_json::from_str(&out).expect("sweep json");
        assert!(swept["deleted"].is_array(), "{out}");

        // URL without a recorded port returns NOT_FOUND cleanly.
        let (e, _, err) = run_cli(&["pgarbor", "branch", "url", "main", "--db", db_s]);
        assert_eq!(e, Exit::NOT_FOUND, "{err}");
    }

    #[test]
    fn cli_parses_run_and_at_flags() {
        let c = Cli::try_parse_from([
            "pgarbor", "run", "--ephemeral", "--from", "main", "--expires", "2h", "--db", "app.pga", "--", "echo", "ok",
        ])
        .expect("parse run");
        assert!(matches!(c.command, cli::Command::Run(_)));

        let c = Cli::try_parse_from([
            "pgarbor", "branch", "create", "past", "--from", "main", "--at", "0/0", "--open-to-roles",
        ])
        .expect("parse branch create --at");
        match c.command {
            cli::Command::Branch(cli::BranchCommand::Create(a)) => {
                assert_eq!(a.at.as_deref(), Some("0/0"));
                assert!(a.open_to_roles);
            }
            _ => panic!("expected branch create"),
        }

        let c = Cli::try_parse_from([
            "pgarbor", "branch", "reset", "feat", "--at", "0/0", "--confirm", "--undo-name", "feat-before",
        ])
        .expect("parse branch reset --at");
        match c.command {
            cli::Command::Branch(cli::BranchCommand::Reset(a)) => {
                assert_eq!(a.at.as_deref(), Some("0/0"));
                assert!(a.confirm);
                assert_eq!(a.undo_name.as_deref(), Some("feat-before"));
            }
            _ => panic!("expected branch reset"),
        }
    }

    #[test]
    fn cli_parses_push_and_pull_oci_flags() {
        let c = Cli::try_parse_from([
            "pgarbor", "push", "app.pga", "--to", "oci://127.0.0.1:5000/org/app:v1",
            "--endpoint", "http://127.0.0.1:5000/pref", "--mask", "mask.toml",
            "--verify", "--timeout-secs", "15", "--max-retries", "2",
        ])
        .expect("parse push");
        match c.command {
            cli::Command::Push(a) => {
                assert_eq!(a.file.as_deref(), Some(std::path::Path::new("app.pga")));
                assert_eq!(a.to, "oci://127.0.0.1:5000/org/app:v1");
                assert_eq!(a.endpoint.as_deref(), Some("http://127.0.0.1:5000/pref"));
                assert_eq!(a.mask.as_deref(), Some(std::path::Path::new("mask.toml")));
                assert!(a.verify);
                assert_eq!(a.timeout_secs, Some(15));
                assert_eq!(a.max_retries, Some(2));
            }
            _ => panic!("expected push"),
        }

        let c = Cli::try_parse_from([
            "pgarbor", "pull", "--from", "oci://127.0.0.1:5000/org/app:v1",
            "--out", "local.pga", "--endpoint", "http://127.0.0.1:5000",
            "--mask", "mask.toml", "--verify", "--timeout-secs", "10", "--max-retries", "1", "--force",
        ])
        .expect("parse pull oci");
        match c.command {
            cli::Command::Pull(a) => {
                assert_eq!(a.from, "oci://127.0.0.1:5000/org/app:v1");
                assert_eq!(a.out, std::path::PathBuf::from("local.pga"));
                assert_eq!(a.endpoint.as_deref(), Some("http://127.0.0.1:5000"));
                assert_eq!(a.mask.as_deref(), Some(std::path::Path::new("mask.toml")));
                assert!(a.verify);
                assert_eq!(a.timeout_secs, Some(10));
                assert_eq!(a.max_retries, Some(1));
                assert!(a.force);
            }
            _ => panic!("expected pull"),
        }

        // No secret auth flags exist on push.
        assert!(Cli::try_parse_from(["pgarbor", "push", "app.pga", "--to", "oci://h/r", "--token", "x"]).is_err());
        assert!(Cli::try_parse_from(["pgarbor", "push", "app.pga", "--to", "oci://h/r", "--password", "x"]).is_err());
    }
}
