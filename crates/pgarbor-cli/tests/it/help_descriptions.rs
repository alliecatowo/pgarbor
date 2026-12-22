//! Every subcommand has its own one-line description in `--help`, and no two
//! subcommands anywhere in the CLI share one (a shared description means a doc
//! comment on a flattened argument struct leaked into the help text).

use clap::{Command, CommandFactory};
use pgarbor_cli::cli::Cli;
use std::collections::BTreeMap;

fn check(cmd: &Command, path: &str, seen: &mut BTreeMap<String, String>, problems: &mut Vec<String>) {
    let subs: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .collect();
    for sub in &subs {
        let name = format!("{path} {}", sub.get_name());
        if sub.get_long_about().is_some() {
            problems.push(format!("`{name}` has a description of several paragraphs"));
        }
        match sub.get_about().map(|a| a.to_string()) {
            None => problems.push(format!("`{name}` has no description")),
            Some(about) if about.trim().is_empty() => {
                problems.push(format!("`{name}` has an empty description"))
            }
            Some(about) => {
                if let Some(first) = seen.get(&about) {
                    problems.push(format!(
                        "`{name}` and `{first}` share the description {about:?}"
                    ));
                } else {
                    seen.insert(about, name.clone());
                }
            }
        }
        check(sub, &name, seen, problems);
    }
}

#[test]
fn every_subcommand_has_a_unique_description() {
    let mut problems = Vec::new();
    check(&Cli::command(), "pgarbor", &mut BTreeMap::new(), &mut problems);
    assert!(
        problems.is_empty(),
        "help descriptions are wrong:\n{}",
        problems.join("\n")
    );
}

#[test]
fn branch_subcommands_describe_themselves() {
    let root = Cli::command();
    let branch = root
        .find_subcommand("branch")
        .expect("branch subcommand exists");
    for name in ["create", "list", "rename", "delete", "reset", "compare", "set-default"] {
        let sub = branch
            .find_subcommand(name)
            .unwrap_or_else(|| panic!("branch {name} exists"));
        let about = sub
            .get_about()
            .map(|a| a.to_string())
            .unwrap_or_default();
        assert!(
            !about.contains("--db"),
            "branch {name} description leaks flag docs: {about:?}"
        );
        assert!(!about.is_empty(), "branch {name} has no description");
    }
}

fn check_args(cmd: &Command, path: &str, problems: &mut Vec<String>) {
    for arg in cmd.get_arguments() {
        let id = arg.get_id().as_str();
        if id == "help" || id == "version" {
            continue;
        }
        if arg.get_help().map_or(true, |h| h.to_string().trim().is_empty()) {
            problems.push(format!("`{path}`: argument `{id}` has no description"));
        }
        if arg.get_long_help().is_some() {
            problems.push(format!("`{path}`: argument `{id}` has a description of several paragraphs"));
        }
        for value in arg.get_possible_values() {
            // Boolean flags report `true`/`false`, which need no description.
            if matches!(value.get_name(), "true" | "false") {
                continue;
            }
            if value.get_help().is_none() {
                problems.push(format!(
                    "`{path}`: value `{}` of `{id}` has no description",
                    value.get_name()
                ));
            }
        }
    }
    for sub in cmd.get_subcommands().filter(|s| s.get_name() != "help") {
        check_args(sub, &format!("{path} {}", sub.get_name()), problems);
    }
}

#[test]
fn branch_resolve_describes_its_own_db_option() {
    let root = Cli::command();
    let help = root
        .find_subcommand("branch")
        .and_then(|branch| branch.find_subcommand("resolve"))
        .and_then(|resolve| resolve.get_arguments().find(|arg| arg.get_id().as_str() == "db"))
        .and_then(|arg| arg.get_help())
        .map(|help| help.to_string());
    assert_eq!(help.as_deref(), Some("Look for the master database here, instead of where the handle says"));
}

#[test]
fn every_option_and_value_has_a_description() {
    let mut problems = Vec::new();
    check_args(&Cli::command(), "pgarbor", &mut problems);
    assert!(
        problems.is_empty(),
        "help descriptions are missing:\n{}",
        problems.join("\n")
    );
}
