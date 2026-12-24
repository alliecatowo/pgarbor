//! Terminal display of statement output (psql `\pset pager`, `\x auto`, `\pset columns`).
//!
//! Everything here is off unless a user asks for it, and the terminal parts only act when stdout is
//! a terminal: piped and scripted output takes the plain path of [`crate::table::Style::default`].
//! * [`PagerMode`] (`\pset pager`): `On` (the default, psql's) pages output that does not fit the
//!   terminal height; `Always` pages every result; `Off` never does. The pager is `$PGARBOR_PAGER`,
//!   then `$PAGER`, then `less -FRSX` (run through `sh -c`, as psql does).
//! * [`width_for`]: the width `\x auto` compares against: `\pset columns N` when set, else the
//!   terminal width, else 0 (unknown, never expands).
//! * [`terminal_size`] reads `TIOCGWINSZ` on stdout; that is the only system call in this module.
use std::io::{IsTerminal, Write};
use std::process::{Command, Stdio};

use crate::ctx::Ctx;
use crate::table::{Expanded, Style};

/// `\pset pager` (psql `pager`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PagerMode {
    /// Page output longer than the terminal.
    #[default]
    On,
    /// Never page.
    Off,
    /// Page every result when stdout is a terminal.
    Always,
}

/// Display options of statement output on the terminal (module docs).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Display {
    /// Table options (`\pset border|null|footer|format|fieldsep|tuples_only`, `\x`, `\a`, `\t`).
    pub style: Style,
    pub pager: PagerMode,
    /// `\pset columns N`; 0 = use the terminal.
    pub columns: usize,
}

impl Display {
    /// The plain output: no pager, default table style.
    pub fn plain() -> Display {
        Display { style: Style::default(), pager: PagerMode::Off, columns: 0 }
    }
}

/// Size of the terminal stdout is attached to, as `(columns, rows)`; `None` when stdout is not a
/// terminal or the size is unknown.
pub fn terminal_size() -> Option<(usize, usize)> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which points at a live local;
    // the fd is stdout, which is a terminal (checked above), and a failing call leaves `size` zero.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if !ok || size.ws_col == 0 || size.ws_row == 0 {
        return None;
    }
    Some((usize::from(size.ws_col), usize::from(size.ws_row)))
}

/// The width `\x auto` and the wrapped format compare against (module docs): `\pset columns`, then
/// `$COLUMNS`, then the terminal, and 0 (unknown) when stdout is not a terminal.
pub fn width_for(display: &Display) -> usize {
    if display.columns > 0 {
        return display.columns;
    }
    if !std::io::stdout().is_terminal() {
        return 0;
    }
    let from_env = std::env::var("COLUMNS").ok().and_then(|value| value.trim().parse::<usize>().ok()).filter(|n| *n > 0);
    from_env.unwrap_or_else(|| terminal_size().map_or(0, |(columns, _)| columns))
}

/// Write the lines of one result to stdout, through the pager when `pager` asks for it.
pub fn emit_text(ctx: &mut Ctx, text: &str, pager: PagerMode) {
    // Output that `\o` redirects goes to its file or pipe, never to a pager on the terminal.
    let size = if pager == PagerMode::Off || ctx.saved_out.is_some() { None } else { terminal_size() };
    let line_count = text.lines().count();
    let page = match (pager, size) {
        (PagerMode::Off, _) | (_, None) => false,
        (PagerMode::Always, Some(_)) => true,
        (PagerMode::On, Some((_, rows))) => line_count >= rows,
    };
    if page {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        if run_pager(&lines) {
            return;
        }
    }
    let _ = ctx.out.write_all(text.as_bytes());
    let _ = ctx.out.flush();
}

/// Feed `lines` to the pager. False when no pager could be started (the caller prints instead).
fn run_pager(lines: &[String]) -> bool {
    let command = ["PGARBOR_PAGER", "PSQL_PAGER", "PAGER"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "less -FRSX".to_string());
    run_pager_command(&command, lines)
}

/// Runs `command` through `sh` with `lines` on its input. False when the shell could not find the command:
/// then nothing was shown, and the caller prints the lines itself.
fn run_pager_command(command: &str, lines: &[String]) -> bool {
    // Ctrl-C belongs to the pager while it runs; the shell must outlive it, as psql does.
    let _interrupt = crate::signals::guard_interrupt().ok();
    let Ok(mut child) = Command::new("sh").arg("-c").arg(command).stdin(Stdio::piped()).spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        for line in lines {
            if writeln!(stdin, "{line}").is_err() {
                break;
            }
        }
    }
    // `sh` exits with 127 for a command it does not find; a pager that the user quits exits otherwise.
    !matches!(child.wait(), Ok(status) if status.code() == Some(127))
}

/// Expanded mode name for messages (psql wording).
pub fn expanded_message(mode: Expanded) -> &'static str {
    match mode {
        Expanded::On => "Expanded display is on.",
        Expanded::Auto => "Expanded display is used automatically.",
        Expanded::Off => "Expanded display is off.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_display_has_no_pager_and_default_style() {
        let plain = Display::plain();
        assert_eq!(plain.pager, PagerMode::Off);
        assert_eq!(plain.style, Style::default());
        assert_eq!(plain.columns, 0);
    }

    #[test]
    fn explicit_columns_win_over_the_terminal() {
        let display = Display { columns: 72, ..Display::plain() };
        assert_eq!(width_for(&display), 72);
    }

    #[test]
    fn expanded_messages_follow_psql() {
        assert_eq!(expanded_message(Expanded::Auto), "Expanded display is used automatically.");
        assert_eq!(expanded_message(Expanded::Off), "Expanded display is off.");
    }

    #[test]
    fn a_pager_that_is_not_installed_leaves_the_result_to_the_caller() {
        // sh exits with 127 for a command it cannot find; the lines then are not shown by any pager.
        assert!(!run_pager_command("pgarbor-no-such-pager --missing", &["1 row".to_string()]));
    }

    #[test]
    fn a_pager_that_runs_takes_the_result_even_when_the_user_quits_it() {
        assert!(run_pager_command("cat > /dev/null", &["1 row".to_string()]));
        assert!(run_pager_command("exit 1", &["1 row".to_string()]));
    }
}
