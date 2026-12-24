//! The backslash commands of the shell, in one table. `\?`, completion and "did you mean" read
//! [`COMMANDS`], and [`parse`] is the one place that splits a command line into its parts.

/// One command: `names[0]` is the name shown and completed, the rest are its aliases.
pub struct MetaCommand {
    pub names: &'static [&'static str],
    /// Arguments as `\?` shows them; empty when there are none.
    pub args: &'static str,
    pub help: &'static str,
    /// `pg_class.relkind`s that complete the argument; `None` completes like SQL.
    pub kinds: Option<&'static str>,
}

const fn command(names: &'static [&'static str], args: &'static str, help: &'static str) -> MetaCommand {
    MetaCommand { names, args, help, kinds: None }
}

const fn relations(names: &'static [&'static str], args: &'static str, help: &'static str, kinds: &'static str) -> MetaCommand {
    MetaCommand { names, args, help, kinds: Some(kinds) }
}

pub const COMMANDS: &[MetaCommand] = &[
    command(&["?"], "", "show this help"),
    command(&["conninfo"], "", "display connection information"),
    relations(&["d"], "[NAME]", "describe relations or one relation", "rpvmfSiI"),
    command(&["dn"], "", "list schemas"),
    relations(&["dt"], "[PATTERN]", "list tables", "rp"),
    relations(&["di"], "[PATTERN]", "list indexes", "iI"),
    relations(&["ds"], "[PATTERN]", "list sequences", "S"),
    relations(&["dv"], "[PATTERN]", "list views", "v"),
    command(&["dT"], "[PATTERN]", "list data types"),
    command(&["dD"], "[PATTERN]", "list domains"),
    command(&["df"], "[PATTERN]", "list functions"),
    relations(&["dm"], "[PATTERN]", "list materialized views", "m"),
    relations(&["dE"], "[PATTERN]", "list foreign tables", "f"),
    command(&["du", "dg"], "[PATTERN]", "list roles (also \\dg)"),
    command(&["dx"], "[PATTERN]", "list installed extensions"),
    command(&["dp", "z"], "[PATTERN]", "list access privileges (also \\z)"),
    command(&["ddp"], "[PATTERN]", "list default access privileges"),
    command(&["dy"], "[PATTERN]", "list event triggers"),
    command(&["sf"], "NAME", "show a function definition"),
    relations(&["sv"], "NAME", "show a view definition", "v"),
    command(&["i"], "FILE", "run commands from FILE"),
    command(&["ir"], "FILE", "run commands from FILE, relative to the running script"),
    command(&["o"], "[FILE]", "send query output to FILE (no argument: back to the terminal)"),
    command(&["set"], "[NAME VALUE]", "set a variable (no argument: list them); use :NAME in SQL"),
    command(&["unset"], "NAME", "remove a variable"),
    command(&["!"], "[COMMAND]", "run a command in the system shell"),
    command(&["c"], "[BRANCH]", "switch to another branch of this file"),
    command(&["h"], "[COMMAND]", "show the syntax of a SQL command"),
    command(&["cd"], "[DIR]", "change the working directory"),
    command(&["copy"], "TABLE FROM|TO FILE", "copy rows between a table (or query) and a file"),
    command(&["echo"], "TEXT", "write text to standard output"),
    command(&["qecho"], "TEXT", "write text to the query output"),
    command(&["warn"], "TEXT", "write text to standard error"),
    command(&["setenv"], "NAME [VALUE]", "set or unset an environment variable"),
    command(&["getenv"], "PSQLVAR ENVVAR", "set a psql variable from an environment variable"),
    command(&["l"], "", "list databases"),
    command(&["branch"], "[list]", "show current branch or list branches"),
    command(&["timing"], "[on|off]", "toggle or set timing of statements"),
    command(&["x"], "[on|off|auto]", "toggle expanded output (auto: when wider than the terminal)"),
    command(&["pset"], "OPTION [VALUE]", "set a display option (border, null, footer, format aligned|unaligned|wrapped|csv|json, fieldsep, tuples_only, expanded, pager, columns)"),
    command(&["a"], "", "toggle unaligned output (\\pset format)"),
    command(&["t"], "[on|off]", "toggle or set rows only, without header and footer"),
    command(&["csv"], "", "toggle CSV output"),
    command(&["if", "elif", "else", "endif"], "EXPR", "run the next block only when EXPR is true (\\elif, \\else, \\endif)"),
    command(&["e"], "[FILE]", "edit the last query (or FILE) in $EDITOR, then run it"),
    command(&["ef"], "[FUNCTION]", "edit a function definition in $EDITOR, then run it"),
    command(&["save"], "NAME [SQL]", "save the last query (or SQL) under NAME"),
    command(&["run"], "NAME", "run a saved query"),
    command(&["saved"], "", "list saved queries"),
    command(&["watch"], "[SECONDS]", "run the last query again every SECONDS (default 2) until Ctrl-C"),
    command(&["export"], "FILE", "write the last result to FILE (.csv or .json)"),
    command(&["restrict"], "KEY", "refuse other backslash commands until \\unrestrict KEY"),
    command(&["unrestrict"], "KEY", "leave restricted mode"),
    command(&["q", "quit"], "", "quit"),
];

/// Splits `\name+ argument` into the name without the backslash and `+`, the `+`, and the argument.
pub fn parse(line: &str) -> (String, bool, String) {
    let body = line.strip_prefix('\\').unwrap_or(line).trim_start();
    let end = body.find(char::is_whitespace).unwrap_or(body.len());
    let head = &body[..end];
    let plus = head.ends_with('+');
    let name = if plus { &head[..head.len() - 1] } else { head };
    (name.to_owned(), plus, body[end..].trim_start().to_owned())
}

/// The command called `name` (without the backslash), by any of its names.
pub fn find(name: &str) -> Option<&'static MetaCommand> {
    COMMANDS.iter().find(|command| command.names.contains(&name))
}

/// Every name and alias, for "did you mean".
pub fn all_names() -> Vec<&'static str> {
    COMMANDS.iter().flat_map(|command| command.names.iter().copied()).collect()
}

/// The lines of `\?`.
pub fn help_lines() -> impl Iterator<Item = String> {
    COMMANDS.iter().map(|command| {
        let usage = format!("\\{} {}", command.names[0], command.args);
        format!("{:<20} {}", usage.trim_end(), command.help)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_listed_once() {
        let mut names = all_names();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    #[test]
    fn parses_plus_and_argument() {
        assert_eq!(parse("\\dt+ foo"), ("dt".to_string(), true, "foo".to_string()));
    }
}
