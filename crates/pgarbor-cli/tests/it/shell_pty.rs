//! `pgarbor shell` on a pseudo-terminal: keys pressed as a person presses them (Ctrl-C, Ctrl-D).

use crate::support::pty::Pty;
use crate::support::*;
use std::time::{Duration, Instant};

/// The end of the prompt: `postgres[main]=# ` for the superuser of a new database, `=> ` otherwise.
const PROMPT: &str = "[main]=";
const WAIT: Duration = Duration::from_secs(20);
const CANCELLED: &str = "canceling statement due to user request";

/// Starts `pgarbor shell` on a fresh database in a terminal of `columns` characters and waits for
/// the first prompt. The history file lives in the test's own folder.
fn start(c: &Cli, columns: u16) -> Pty {
    c.init();
    let mut command = c.command();
    command.arg("shell").arg(path(&c.db)).env("TERM", "xterm-256color").env("PGARBOR_HISTORY", c.dir.path().join("history"));
    let mut pty = Pty::spawn(command, columns, 24).unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty
}

#[test]
fn ctrl_c_at_the_prompt_leaves_the_shell_running() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.interrupt().unwrap();
    pty.expect(PROMPT, WAIT).unwrap();
    pty.send("select 7 as seven;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.send("\\q\r").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
}

#[test]
fn ctrl_d_at_the_prompt_ends_the_shell() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("\u{4}").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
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
    pty.send("\\q\r").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
}

#[test]
fn ctrl_c_in_the_pause_of_watch_stops_it_at_once() {
    let c = Cli::new();
    let mut pty = start(&c, 80);
    pty.send("select pg_sleep(0.1) as done;\r").unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    pty.send("\\watch 1\r").unwrap();
    pty.expect("run 2", WAIT).unwrap();
    pty.expect("(1 row)", WAIT).unwrap();
    let pressed = Instant::now();
    pty.interrupt().unwrap();
    pty.expect(PROMPT, Duration::from_secs(5)).unwrap();
    assert!(pressed.elapsed() < Duration::from_secs(2), "watch stopped after {:?}", pressed.elapsed());
    pty.send("\\q\r").unwrap();
    assert_eq!(pty.wait_exit(WAIT).and_then(|s| s.code()), Some(0));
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
