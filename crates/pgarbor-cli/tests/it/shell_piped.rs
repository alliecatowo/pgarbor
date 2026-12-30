//! Piped `pgarbor shell` output has no escape sequences, and it does not change when the
//! terminal extras are switched on or off: a pipe gets PostgreSQL's bytes in every setting.

use crate::support::*;
use std::io::Write;
use std::process::Stdio;

const SCRIPT: &str = "select 1 as a, 'x' as b;\n\
select 1 + ;\n\
\\pset border 2\n\
select 2 as two;\n\
\\x on\n\
select 3 as three;\n\
\\x off\n\
select null::int as z;\n\
\\pset null '~'\n\
select null::int as z;\n\
select 'a' || E'\\n' || 'b' as multi;\n\
\\?\n\
\\d\n\
select * from no_such_table;\n";

/// The output of the shell run over a pipe with `env` set (and `extra` arguments).
fn piped(env: &[(&str, &str)], extra: &[&str]) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let c = Cli::new();
    c.init();
    let mut command = c.command();
    command.arg("shell").arg(path(&c.db)).args(extra);
    command.env_remove("PGARBOR_EXTRAS").env_remove("NO_COLOR").env_remove("TERM");
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(SCRIPT.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code(), out.stdout, out.stderr)
}

#[test]
fn piped_shell_output_has_no_escapes_and_is_the_same_with_every_extra_switched() {
    let (code, plain, errors) = piped(&[], &[]);
    assert_eq!(code, Some(0));
    assert!(!plain.contains(&0x1b), "an escape sequence reached a pipe: {:?}", String::from_utf8_lossy(&plain));
    assert!(!errors.contains(&0x1b));
    type Variant<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);
    let variants: [Variant<'_>; 6] = [
        (&[("PGARBOR_EXTRAS", "0")], &[]),
        (&[("PGARBOR_EXTRAS", "1")], &[]),
        (&[("NO_COLOR", "1")], &[]),
        (&[("TERM", "dumb")], &[]),
        (&[("TERM", "xterm-256color")], &[]),
        (&[("PGARBOR_EXTRAS", "0"), ("TERM", "xterm-256color")], &["--color", "never"]),
    ];
    for (env, extra) in variants {
        let (code, out, err) = piped(env, extra);
        assert_eq!(code, Some(0), "{env:?} {extra:?}");
        assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(&plain), "{env:?} {extra:?}");
        assert_eq!(String::from_utf8_lossy(&err), String::from_utf8_lossy(&errors), "{env:?} {extra:?}");
    }
}
