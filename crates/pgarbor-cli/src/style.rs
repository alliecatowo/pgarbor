//! The one rule for color (issue 146, unit p17-sugar-color). Every colored piece of output asks
//! this module; nothing else reads `NO_COLOR`, `TERM` or the terminal state.
//!
//! ## The rule ([`wants_color`])
//! * `--color always` / `--color never` decide on their own (global flag; default `auto`).
//! * `auto` colors a stream only when ALL of these hold: the stream is a terminal, `NO_COLOR` is
//!   unset or empty (https://no-color.org), `TERM` is not `dumb`, and on Windows the console
//!   accepts ANSI escape sequences ([`windows_ansi_ok`] turns them on).
//! * Off means plain text: [`paint`] returns the text unchanged, so piped output is byte for byte
//!   what it was before colors existed.
//!
//! ## Where color goes
//! * help and usage text on stdout (clap styles, [`help_styles`]; [`clap_choice`]);
//! * `ERROR`, `WARNING` and `HINT` labels on stderr ([`crate::render`], [`crate::ctx`]);
//! * `+`/`-` lines of branch diff and compare on stdout ([`crate::cmd::branch`]);
//! * the line editor's highlighting in `shell` (stdout, [`crate::line_edit`]).
//!
//! ## Pre-parse
//! clap colors its own help and usage errors before the command line is fully parsed, so
//! [`when_from_args`] reads `--color` from the raw arguments first. It stops at `--`. An invalid
//! value is left for clap to report.

use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;

use clap::builder::styling::{AnsiColor, Effects, Style, Styles};

/// `--color auto|always|never`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorWhen {
    /// On a terminal, unless NO_COLOR is set or TERM is dumb.
    #[default]
    Auto,
    /// Also in pipes and files.
    Always,
    /// Plain text.
    Never,
}

/// Which process stream a piece of output goes to (the terminal check depends on it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// SGR parameters (`ESC [ <sgr> m`) for the severity labels, as PostgreSQL's `error=01;31`,
/// `warning=01;35` and `note=01;36` defaults (hint uses the note color).
pub const SGR_ERROR: &str = "01;31";
pub const SGR_WARNING: &str = "01;35";
pub const SGR_HINT: &str = "01;36";
/// Added and removed lines of `branch diff` and `branch compare`.
pub const SGR_ADDED: &str = "32";
pub const SGR_REMOVED: &str = "31";
pub const SGR_CHANGED: &str = "33";
/// Semantic status and emphasis tokens.
pub const SGR_OK: &str = "32";
pub const SGR_DIM: &str = "2";
pub const SGR_BOLD: &str = "1";
pub const SGR_CYAN: &str = "36";
pub const SGR_BOLD_CYAN: &str = "01;36";

/// The rule as a pure function: `is_terminal` is the stream's terminal state, `no_color` and
/// `term` are the values of `NO_COLOR` and `TERM` (`None` when unset).
pub fn wants_color(when: ColorWhen, is_terminal: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    match when {
        ColorWhen::Always => true,
        ColorWhen::Never => false,
        ColorWhen::Auto => is_terminal && no_color.is_none_or(OsStr::is_empty) && term != Some(OsStr::new("dumb")),
    }
}

/// Should `stream` get ANSI color for the given `--color` choice, in this process right now?
pub fn enabled(when: ColorWhen, stream: Stream) -> bool {
    let is_terminal = match stream {
        Stream::Stdout => std::io::stdout().is_terminal(),
        Stream::Stderr => std::io::stderr().is_terminal(),
    };
    let wanted = wants_color(when, is_terminal, std::env::var_os("NO_COLOR").as_deref(), std::env::var_os("TERM").as_deref());
    wanted && windows_ansi_ok(when, is_terminal)
}

/// Can `stream` take ANSI sequences at all: it is a terminal, `TERM` is not `dumb`, and on Windows
/// the console accepts them. Progress lines use this (erasing a line is not color, so `NO_COLOR`
/// and `--color` do not switch it off).
pub fn ansi_terminal(stream: Stream) -> bool {
    let is_terminal = match stream {
        Stream::Stdout => std::io::stdout().is_terminal(),
        Stream::Stderr => std::io::stderr().is_terminal(),
    };
    is_terminal && std::env::var_os("TERM").as_deref() != Some(OsStr::new("dumb")) && windows_ansi_ok(ColorWhen::Auto, is_terminal)
}

/// On Windows, colors need the console's virtual terminal mode; if the console refuses it, the
/// text stays plain. `always` on a redirected handle (no console at all) still writes ANSI, as asked.
#[cfg(windows)]
fn windows_ansi_ok(when: ColorWhen, is_terminal: bool) -> bool {
    match anstyle_query::windows::enable_ansi_colors() {
        Some(supported) => supported,
        None => when == ColorWhen::Always && !is_terminal,
    }
}

#[cfg(not(windows))]
fn windows_ansi_ok(_when: ColorWhen, _is_terminal: bool) -> bool {
    true
}

/// One line of a schema diff (`+ table public.t`, `- column ...`, `~ column ...`): added green,
/// removed red, modified yellow. Plain when `on` is false.
pub fn diff_line(on: bool, line: &str) -> String {
    let sgr = match line.as_bytes().first() {
        Some(b'+') => SGR_ADDED,
        Some(b'-') => SGR_REMOVED,
        Some(b'~') => SGR_CHANGED,
        _ => return line.to_string(),
    };
    paint(on, sgr, line)
}

/// One differing key of a compare sample (`change` is `only_in_a`, `only_in_b` or `changed`):
/// keys only in a are removed going a to b (red), keys only in b are added (green).
pub fn key_change_line(on: bool, change: &str, line: &str) -> String {
    let sgr = match change {
        "only_in_a" => SGR_REMOVED,
        "only_in_b" => SGR_ADDED,
        "changed" => SGR_CHANGED,
        _ => return line.to_string(),
    };
    paint(on, sgr, line)
}

/// `text` wrapped in `ESC[<sgr>m` ... `ESC[0m` when `on`, else `text` unchanged.
pub fn paint(on: bool, sgr: &str, text: &str) -> String {
    if on { format!("\x1b[{sgr}m{text}\x1b[0m") } else { text.to_string() }
}

/// The `--color` value in the raw arguments (`--color X` or `--color=X`, last one wins), before `--`.
/// Missing or invalid means `auto`; clap reports an invalid value when it parses.
pub fn when_from_args<I, T>(args: I) -> ColorWhen
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut when = ColorWhen::Auto;
    let mut args = args.into_iter().map(Into::into);
    args.next(); // program name
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy().into_owned();
        if arg == "--" {
            break;
        }
        let value = if arg == "--color" {
            args.next().map(|v| v.to_string_lossy().into_owned())
        } else {
            arg.strip_prefix("--color=").map(str::to_string)
        };
        if let Some(value) = value {
            when = match value.as_str() {
                "always" => ColorWhen::Always,
                "never" => ColorWhen::Never,
                _ => ColorWhen::Auto,
            };
        }
    }
    when
}

/// clap's color choice for help and usage errors (stdout decides; clap writes both).
pub fn clap_choice(when: ColorWhen) -> clap::ColorChoice {
    if enabled(when, Stream::Stdout) { clap::ColorChoice::Always } else { clap::ColorChoice::Never }
}

/// The help palette: headings bold and underlined, flags and commands bold cyan, placeholders
/// cyan, errors bold red.
pub fn help_styles() -> Styles {
    Styles::styled()
        .header(Style::new().effects(Effects::BOLD | Effects::UNDERLINE))
        .usage(Style::new().effects(Effects::BOLD | Effects::UNDERLINE))
        .literal(Style::new().effects(Effects::BOLD).fg_color(Some(AnsiColor::Cyan.into())))
        .placeholder(Style::new().fg_color(Some(AnsiColor::Cyan.into())))
        .error(Style::new().effects(Effects::BOLD).fg_color(Some(AnsiColor::Red.into())))
        .valid(Style::new().effects(Effects::BOLD | Effects::UNDERLINE))
        .invalid(Style::new().effects(Effects::BOLD).fg_color(Some(AnsiColor::Yellow.into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_needs_a_terminal_no_color_and_a_capable_term() {
        let empty = OsStr::new("");
        let set = OsStr::new("1");
        let dumb = OsStr::new("dumb");
        let xterm = OsStr::new("xterm-256color");
        assert!(wants_color(ColorWhen::Auto, true, None, Some(xterm)));
        assert!(wants_color(ColorWhen::Auto, true, None, None));
        assert!(!wants_color(ColorWhen::Auto, false, None, Some(xterm)));
        assert!(!wants_color(ColorWhen::Auto, true, Some(set), Some(xterm)));
        assert!(wants_color(ColorWhen::Auto, true, Some(empty), Some(xterm)), "an empty NO_COLOR is unset");
        assert!(!wants_color(ColorWhen::Auto, true, None, Some(dumb)));
    }

    #[test]
    fn always_and_never_ignore_the_environment() {
        let set = OsStr::new("1");
        let dumb = OsStr::new("dumb");
        assert!(wants_color(ColorWhen::Always, false, Some(set), Some(dumb)));
        assert!(!wants_color(ColorWhen::Never, true, None, Some(OsStr::new("xterm"))));
    }

    #[test]
    fn paint_is_identity_when_off() {
        assert_eq!(paint(false, SGR_ERROR, "ERROR"), "ERROR");
        assert_eq!(paint(true, SGR_ERROR, "ERROR"), "\x1b[01;31mERROR\x1b[0m");
    }

    #[test]
    fn semantic_tokens_format_expected_sgr_codes() {
        assert_eq!(paint(true, SGR_OK, "ok"), "\x1b[32mok\x1b[0m");
        assert_eq!(paint(true, SGR_DIM, "[deleted]"), "\x1b[2m[deleted]\x1b[0m");
        assert_eq!(paint(true, SGR_BOLD, "file:"), "\x1b[1mfile:\x1b[0m");
        assert_eq!(paint(true, SGR_CYAN, "served by"), "\x1b[36mserved by\x1b[0m");
        assert_eq!(paint(true, SGR_BOLD_CYAN, "main"), "\x1b[01;36mmain\x1b[0m");
        assert_eq!(paint(false, SGR_BOLD_CYAN, "main"), "main");
    }

    #[test]
    fn diff_and_compare_lines_are_colored_only_when_on() {
        assert_eq!(diff_line(false, "+ table public.t"), "+ table public.t");
        assert_eq!(diff_line(true, "+ table public.t"), "\x1b[32m+ table public.t\x1b[0m");
        assert_eq!(diff_line(true, "- column public.t.x"), "\x1b[31m- column public.t.x\x1b[0m");
        assert_eq!(diff_line(true, "~ column public.t.y: type integer -> bigint"), "\x1b[33m~ column public.t.y: type integer -> bigint\x1b[0m");
        assert_eq!(diff_line(true, "no schema changes"), "no schema changes", "unknown lines stay plain");
        assert_eq!(key_change_line(true, "only_in_a", "Heap x"), "\x1b[31mHeap x\x1b[0m");
        assert_eq!(key_change_line(true, "only_in_b", "Heap x"), "\x1b[32mHeap x\x1b[0m");
        assert_eq!(key_change_line(false, "only_in_b", "Heap x"), "Heap x");
    }

    #[test]
    fn color_flag_is_read_before_the_separator() {
        let args = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(when_from_args(args(&["pgarbor"])), ColorWhen::Auto);
        assert_eq!(when_from_args(args(&["pgarbor", "--color", "never", "exec"])), ColorWhen::Never);
        assert_eq!(when_from_args(args(&["pgarbor", "exec", "--color=always"])), ColorWhen::Always);
        assert_eq!(when_from_args(args(&["pgarbor", "exec", "--", "--color=never"])), ColorWhen::Auto);
        assert_eq!(when_from_args(args(&["pgarbor", "--color", "bogus"])), ColorWhen::Auto);
    }
}
