//! `pgarbor man`: roff man pages built from the same clap grammar as the parser, one page for the
//! top level and one per command and nested subcommand (`pgarbor.1`, `pgarbor-branch.1`,
//! `pgarbor-branch-create.1`, ...). Fully implemented, no lease.
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use clap::{Arg, Command as ClapCommand, CommandFactory};

use crate::cli::{Cli, ManArgs};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

/// One generated page: its file name and roff source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub file: String,
    pub text: String,
}

/// Every page, the top-level page first.
pub fn pages() -> Vec<Page> {
    let mut cmd = Cli::command();
    cmd.build();
    let mut out = Vec::new();
    collect(&cmd, &["pgarbor"], &mut out);
    out
}

fn collect(cmd: &ClapCommand, words: &[&str], out: &mut Vec<Page>) {
    out.push(Page { file: format!("{}.1", words.join("-")), text: render(cmd, words) });
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let mut next = words.to_vec();
        next.push(sub.get_name());
        collect(sub, &next, out);
    }
}

/// Escape one line of roff text: backslashes and hyphens are escaped, and a line that starts with a
/// control character is protected with `\&`.
fn esc_line(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    if line.starts_with('.') || line.starts_with('\'') {
        s.push_str("\\&");
    }
    for ch in line.chars() {
        match ch {
            '\\' => s.push_str("\\e"),
            '-' => s.push_str("\\-"),
            c => s.push(c),
        }
    }
    s
}

/// Escape a block of help text, keeping paragraph breaks as `.PP`.
fn esc_block(text: &str) -> String {
    let mut out = String::new();
    let mut first = true;
    for para in text.split("\n\n") {
        let flat: Vec<String> = para.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        if flat.is_empty() {
            continue;
        }
        if !first {
            out.push_str(".PP\n");
        }
        first = false;
        let joined = flat.join(" ");
        out.push_str(&esc_line(&joined));
        out.push('\n');
    }
    out
}

fn first_line(text: &str) -> &str {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

fn takes_value(arg: &Arg) -> bool {
    arg.get_action().takes_values()
}

fn flag_label(arg: &Arg) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(short) = arg.get_short() {
        parts.push(format!("\\fB\\-{}\\fR", esc_line(&short.to_string())));
    }
    if let Some(long) = arg.get_long() {
        parts.push(format!("\\fB\\-\\-{}\\fR", esc_line(long)));
    }
    let mut label = parts.join(", ");
    if takes_value(arg) {
        let name = arg
            .get_value_names()
            .and_then(|names| names.first())
            .map(|n| n.as_str().to_string())
            .unwrap_or_else(|| arg.get_id().as_str().to_uppercase());
        let _ = write!(label, " \\fI{}\\fR", esc_line(&name));
    }
    label
}

fn render(cmd: &ClapCommand, words: &[&str]) -> String {
    let display = words.join(" ");
    let title = words.join("-").to_uppercase();
    let mut s = String::new();
    let _ = writeln!(s, ".TH {} 1", esc_line(&title));

    s.push_str(".SH NAME\n");
    let about = cmd.get_about().map(|a| a.to_string()).unwrap_or_default();
    let _ = writeln!(s, "{} \\- {}", esc_line(&display), esc_line(first_line(&about)));

    let positionals: Vec<&Arg> = cmd.get_arguments().filter(|a| a.is_positional() && !a.is_hide_set()).collect();
    let options: Vec<&Arg> = cmd.get_arguments().filter(|a| !a.is_positional() && !a.is_hide_set()).collect();
    let subs: Vec<&ClapCommand> = cmd.get_subcommands().filter(|c| !c.is_hide_set() && c.get_name() != "help").collect();

    s.push_str(".SH SYNOPSIS\n");
    let mut synopsis = format!("\\fB{}\\fR", esc_line(&display));
    if !options.is_empty() {
        synopsis.push_str(" [\\fIOPTIONS\\fR]");
    }
    if !subs.is_empty() {
        synopsis.push_str(" \\fICOMMAND\\fR");
    }
    for arg in &positionals {
        let name = esc_line(&arg.get_id().as_str().to_uppercase());
        if arg.is_required_set() {
            let _ = write!(synopsis, " \\fI{name}\\fR");
        } else {
            let _ = write!(synopsis, " [\\fI{name}\\fR]");
        }
    }
    let _ = writeln!(s, "{synopsis}");

    let long_about = cmd.get_long_about().or_else(|| cmd.get_about()).map(|a| a.to_string()).unwrap_or_default();
    if !long_about.trim().is_empty() {
        s.push_str(".SH DESCRIPTION\n");
        s.push_str(&esc_block(&long_about));
    }

    if !positionals.is_empty() {
        s.push_str(".SH ARGUMENTS\n");
        for arg in &positionals {
            let name = esc_line(&arg.get_id().as_str().to_uppercase());
            let _ = writeln!(s, ".TP\n\\fI{name}\\fR");
            let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
            s.push_str(&esc_block(&help));
        }
    }

    if !options.is_empty() {
        s.push_str(".SH OPTIONS\n");
        for arg in &options {
            let _ = writeln!(s, ".TP\n{}", flag_label(arg));
            let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
            s.push_str(&esc_block(&help));
        }
    }

    if !subs.is_empty() {
        s.push_str(".SH COMMANDS\n");
        for sub in &subs {
            let about = sub.get_about().map(|a| a.to_string()).unwrap_or_default();
            let _ = writeln!(s, ".TP\n\\fB{}\\fR", esc_line(sub.get_name()));
            s.push_str(&esc_block(first_line(&about)));
        }
    }

    // The examples are the `Examples:` block of `--help` (`after_help`), copied line for line.
    if let Some(help) = cmd.get_after_help().map(|h| h.to_string()) {
        let examples: Vec<&str> = help.lines().map(str::trim).skip_while(|l| *l != "Examples:").skip(1).filter(|l| !l.is_empty()).collect();
        if !examples.is_empty() {
            s.push_str(".SH EXAMPLES\n.nf\n");
            for line in examples {
                let _ = writeln!(s, "{}", esc_line(line));
            }
            s.push_str(".fi\n");
        }
    }
    s
}

pub fn run(ctx: &mut Ctx, a: &ManArgs) -> CliResult<Exit> {
    let all = pages();
    match &a.out_dir {
        None => {
            let top = all.iter().find(|p| p.file == "pgarbor.1").ok_or_else(|| CliError::internal("missing top-level man page"))?;
            ctx.out.write_all(top.text.as_bytes()).map_err(|e| CliError::io("write man page", &e))?;
            ctx.out.flush().map_err(|e| CliError::io("write man page", &e))?;
        }
        Some(dir) => {
            write_pages(dir, &all)?;
            if ctx.json {
                let files: Vec<&str> = all.iter().map(|p| p.file.as_str()).collect();
                ctx.emit_json(&serde_json::json!({ "directory": dir.display().to_string(), "pages": files }))?;
            } else {
                ctx.out_line(&format!("wrote {} man pages to {}", all.len(), dir.display()));
            }
        }
    }
    Ok(Exit::OK)
}

fn write_pages(dir: &Path, all: &[Page]) -> CliResult<()> {
    std::fs::create_dir_all(dir).map_err(|e| CliError::io("create man page directory", &e))?;
    for page in all {
        let path = dir.join(&page.file);
        std::fs::write(&path, page.text.as_bytes()).map_err(|e| CliError::io("write man page", &e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::pages;

    #[test]
    fn every_page_carries_the_examples_of_its_command() {
        for page in pages() {
            assert!(page.text.contains(".SH EXAMPLES\n.nf\npgarbor "), "{} has no EXAMPLES section", page.file);
        }
    }

    #[test]
    fn top_level_and_shell_pages_carry_sections_and_value_names() {
        let all = pages();
        let top = all.iter().find(|p| p.file == "pgarbor.1").expect("pgarbor.1");
        for section in [".TH PGARBOR 1", ".SH NAME", ".SH SYNOPSIS", ".SH OPTIONS", ".SH COMMANDS"] {
            assert!(top.text.contains(section), "missing {section} in pgarbor.1");
        }
        let exec = all.iter().find(|p| p.file == "pgarbor-exec.1").expect("pgarbor-exec.1");
        assert!(exec.text.contains("\\fIFILE\\fR"), "expected FILE value name in pgarbor-exec.1");
    }
}
