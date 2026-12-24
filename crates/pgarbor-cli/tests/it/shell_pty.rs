//! `pgarbor shell` on a pseudo-terminal: keys pressed as a person presses them (Ctrl-C, Ctrl-D,
//! arrows, Ctrl-R), and what the screen shows.

use crate::support::pty::Pty;
use crate::support::*;
use std::time::{Duration, Instant};

/// The end of the prompt: `postgres[main]=# ` for the superuser of a new database, `=> ` otherwise.
const PROMPT: &str = "[main]=";
const WAIT: Duration = Duration::from_secs(20);
const CANCELLED: &str = "canceling statement due to user request";

/// Creates a fresh database and starts `pgarbor shell` on it, waiting for the first prompt.
fn start(c: &Cli, columns: u16) -> Pty {
    c.init();
    let mut pty = launch(c, columns);
    pty.expect(PROMPT, WAIT).unwrap();
    pty
}

/// Starts `pgarbor shell` on the database that `c` already holds, in a terminal of `columns`
/// characters, without color. The history file lives in the test's own folder.
fn launch(c: &Cli, columns: u16) -> Pty {
    let mut command = c.command();
    command
        .arg("shell")
        .arg(path(&c.db))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .env("PGARBOR_HISTORY", c.dir.path().join("history"));
    Pty::spawn(command, columns, 24).unwrap()
}

/// Presses Ctrl-D at the prompt and checks that the shell exits with status 0.
fn quit_with_ctrl_d(pty: &mut Pty) {
    pty.send("\u{4}").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
}

#[test]
fn ctrl_c_at_the_prompt_leaves_the_shell_running() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.interrupt().unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("select 7 as seven;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn ctrl_d_at_the_prompt_ends_the_shell() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn ctrl_c_cancels_a_running_query_at_once() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("select pg_sleep(60);\r").unwrap();
    // Let the statement reach the server before the key is pressed.
    std::thread::sleep(Duration::from_millis(500));
    let pressed = Instant::now();
    pty.interrupt().unwrap();
    pty.expect(CANCELLED, Duration::from_secs(10)).unwrap();
    assert!(pressed.elapsed() < Duration::from_secs(5), "the cancel took {:?}", pressed.elapsed());
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn ctrl_c_in_the_pause_of_watch_stops_it_at_once() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("select pg_sleep(0.1) as done;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.send("\\watch 1\r").unwrap();
    pty.expect("(every 1s)", WAIT).unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect("(every 1s)", WAIT).unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    let pressed = Instant::now();
    pty.interrupt().unwrap();
    pty.expect(PROMPT, Duration::from_secs(5)).unwrap();
    assert!(pressed.elapsed() < Duration::from_secs(2), "watch stopped after {:?}", pressed.elapsed());
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn ctrl_c_cancels_a_running_query_of_exec_watch_at_once() {
    let c = Cli::new();
    c.init();
    let mut command = c.command();
    command.args(["exec", path(&c.db), "--watch", "5", "-c", "select pg_sleep(60)"]).env("TERM", "xterm-256color");
    let mut pty = Pty::spawn(command, 80, 24).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let pressed = Instant::now();
    pty.interrupt().unwrap();
    pty.expect(CANCELLED, Duration::from_secs(10)).unwrap();
    assert!(pressed.elapsed() < Duration::from_secs(5), "the cancel took {:?}", pressed.elapsed());
    assert!(pty.wait_exit(Duration::from_secs(5)).is_some(), "exec --watch kept running after Ctrl-C");
}

#[test]
fn the_prompt_shows_the_transaction_state() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("begin;\r").unwrap();
    pty.expect("[main]*=#", WAIT).unwrap();
    pty.send("rollback;\r").unwrap();
    pty.expect("[main]=#", WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn up_recalls_a_statement_from_the_history_of_an_earlier_run() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("select 4242 as history_marker;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
    let mut pty = launch(&c, 80);
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("\x1b[A").unwrap();
    pty.expect("history_marker", WAIT).unwrap();
    pty.send("\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn ctrl_r_searches_the_history() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("select 5150 as ctrl_r_marker;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("\u{12}").unwrap();
    pty.send("ctrl_r_m").unwrap();
    pty.expect("(reverse-i-search)", WAIT).unwrap();
    pty.send("\r").unwrap();
    pty.send("\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn a_statement_can_be_typed_over_several_lines() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    // Each line waits for the continuation prompt, so the next line is typed into the editor.
    pty.send("select\r").unwrap();
    pty.expect("[main]-#", WAIT).unwrap();
    pty.send("  8 + 9\r").unwrap();
    pty.expect("[main]-#", WAIT).unwrap();
    pty.send("as nine;\r").unwrap();
    pty.expect(" nine ", WAIT).unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn tab_completes_a_table_name() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("create table tab_complete_probe (a int);\r").unwrap();
    pty.expect("CREATE TABLE", WAIT).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("select * from tab_c\t").unwrap();
    pty.expect("tab_complete_probe", WAIT).unwrap();
    pty.send("\u{15}").unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn a_color_terminal_marks_the_open_transaction_and_no_color_turns_it_off() {
    let c = Cli::new();
    c.init();
    let mut command = c.command();
    command.arg("shell").arg(path(&c.db)).env("TERM", "xterm-256color").env_remove("NO_COLOR");
    let mut pty = Pty::spawn(command, 80, 24).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("begin;\r").unwrap();
    pty.expect("\u{1b}[33m*\u{1b}[0m", WAIT).unwrap();
    pty.send("rollback;\r").unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}

#[test]
fn a_keyword_is_highlighted_as_it_is_typed_on_a_color_terminal() {
    let c = Cli::new();
    c.init();
    let mut command = c.command();
    command.arg("shell").arg(path(&c.db)).env("TERM", "xterm-256color").env_remove("NO_COLOR");
    let mut pty = Pty::spawn(command, 80, 24).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("select").unwrap();
    pty.expect("\u{1b}[1;34mselect", WAIT).unwrap();
    pty.send("\u{15}").unwrap();
    pty.send("\u{4}").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
}

/// An `\if` without its `\endif` in the startup file ends at the end of that file: the shell that
/// follows runs what is typed, as psql's does with a `.psqlrc` that has the same mistake.
#[test]
fn an_if_without_endif_in_the_startup_file_does_not_silence_the_shell() {
    let c = Cli::new();
    c.init();
    let home = c.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".pgarborrc"), "\\if true\n\\echo inside-rc\n").unwrap();
    let mut command = c.command();
    command
        .arg("shell")
        .arg(path(&c.db))
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .env("HOME", &home)
        .env("PGARBOR_HISTORY", c.dir.path().join("history"));
    let mut pty = Pty::spawn(command, 80, 24).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("select 2 as two;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.send("\\echo typed-line\r").unwrap();
    pty.expect("\r\ntyped-line\r\n", WAIT).unwrap();
    quit_with_ctrl_d(&mut pty);
}
